use super::*;

/// Advertised id of the mode config option, matching ACP's `mode` category id, so
/// the write-gate can read a mode applied through `session/set_config_option`.
const MODE_CONFIG_OPTION_ID: &str = "mode";

/// Append `value` to `path` as one JSON line, creating the file on first use.
pub(crate) fn append_json_line(
    path: &std::path::Path,
    value: &serde_json::Value,
) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{value}")
}

#[derive(Debug, Clone)]
pub(crate) struct CreatedSession {
    pub(crate) id: String,
    pub(crate) cwd: PathBuf,
}

#[derive(Debug)]
pub(crate) struct PlaceboState {
    pub(crate) args: AcpArgs,
    pub(crate) title: String,
    pub(crate) next_session: u64,
    pub(crate) created_sessions: Vec<CreatedSession>,
    /// Session ids this process holds open. A real adapter keeps session state
    /// in memory, so a restarted one knows only what the client re-attached;
    /// `--reject-unopened-session-prompt` makes the placebo behave that way.
    pub(crate) opened_sessions: HashSet<String>,
    /// Two cancel signals for two fixture modes that never run in one process. The set
    /// is a consumable pending-cancel for the inline finish path: a cancel with no live
    /// turn is claimed by the next turn to complete. The count is epoch state for the
    /// off-loop settle fixture (`--prompt-settle-cancel-after-ms`): a turn captures it at
    /// start and settles cancelled once it climbs, so every turn parked at cancel time
    /// observes one cancel and turns that start later do not inherit it.
    pub(crate) cancelled_sessions: HashSet<String>,
    pub(crate) session_cancels: HashMap<String, u64>,
    pub(crate) client_capabilities: Option<ClientCapabilities>,
    /// Values applied via `session/set_config_option`, keyed by `(session_id, config_id)` so a set
    /// on one session never leaks into another's advertised currents.
    pub(crate) config_option_values: BTreeMap<(String, String), SessionConfigOptionValue>,
    /// Set once a `session/set_mode` applies the `--expect-mode` value, so a test can
    /// prove the native mode lane actually fired.
    pub(crate) mode_configured: bool,
    /// The native mode applied via `session/set_mode`, keyed by session id, so the
    /// testflight-write gate can read each session's effective mode.
    pub(crate) native_mode_applied: HashMap<String, String>,
    /// Prompts received per session, so the session's first gets no cursor.
    pub(crate) prompt_counts: HashMap<String, u64>,
}

impl PlaceboState {
    pub(crate) fn new(args: AcpArgs) -> Self {
        let title = env_assertion_title(&args);
        Self {
            args,
            title,
            next_session: 0,
            created_sessions: Vec::new(),
            opened_sessions: HashSet::new(),
            cancelled_sessions: HashSet::new(),
            session_cancels: HashMap::new(),
            client_capabilities: None,
            config_option_values: BTreeMap::new(),
            mode_configured: false,
            native_mode_applied: HashMap::new(),
            prompt_counts: HashMap::new(),
        }
    }

    /// Count a prompt on `session_id` and return the cursor id to announce for it, if any.
    pub(crate) fn fork_cursor_for_next_prompt(&mut self, session_id: &str) -> Option<String> {
        let ordinal = self.prompt_counts.entry(session_id.to_owned()).or_insert(0);
        *ordinal += 1;
        let ordinal = *ordinal;
        let advertised = self
            .client_capabilities
            .as_ref()
            .and_then(|caps| caps.session.as_ref())
            .and_then(|session| session.cursors.as_ref())
            .is_some();
        (self.args.announce_fork_cursors
            && advertised
            && ordinal > 1
            && self.args.cursorless_prompt != Some(ordinal))
        .then(|| format!("{FORK_CURSOR_PREFIX}{ordinal}"))
    }

    /// `--response-cursor-ids`: the cursor id of the session's latest prompt.
    pub(crate) fn response_cursor_id(&self, session_id: &str) -> Option<String> {
        let ordinal = self.prompt_counts.get(session_id)?;
        self.args
            .response_cursor_ids
            .then(|| format!("{FORK_CURSOR_PREFIX}{ordinal}"))
    }

    /// A session's effective mode across both wire lanes: a `mode` config option
    /// applied via `session/set_config_option`, else a native mode applied via
    /// `session/set_mode`, else the advertised native current. `None` when neither
    /// a mode config option nor `--session-mode` was configured.
    pub(crate) fn effective_mode(&self, session_id: &str) -> Option<String> {
        if let Some(applied) = self.applied_value_id(session_id, MODE_CONFIG_OPTION_ID) {
            return Some(applied);
        }
        if let Some(applied) = self.native_mode_applied.get(session_id) {
            return Some(applied.clone());
        }
        self.session_modes()
            .map(|modes| modes.current_mode_id.0.to_string())
    }

    /// Whether the testflight artifact should be written for this session. Without
    /// `--testflight-write-modes` every mode writes (the default behavior); with it,
    /// only a listed effective mode does, simulating a write-blocking mode.
    pub(crate) fn testflight_write_allowed(&self, session_id: &str) -> bool {
        if self.args.testflight_write_modes.is_empty() {
            return true;
        }
        match self.effective_mode(session_id) {
            Some(mode) => self.args.testflight_write_modes.contains(&mode),
            None => false,
        }
    }

    /// The native `modes` block advertised on `session/new`, or `None` when no
    /// `--session-mode` was configured.
    pub(crate) fn session_modes(&self) -> Option<SessionModeState> {
        if self.args.session_mode.is_empty() {
            return None;
        }
        // A current id absent from the available set would advertise invalid
        // state, so an unknown `--session-mode-current` falls back to the first.
        let current = self
            .args
            .session_mode_current
            .clone()
            .filter(|current| self.args.session_mode.contains(current))
            .unwrap_or_else(|| self.args.session_mode[0].clone());
        let available = self
            .args
            .session_mode
            .iter()
            .map(|id| SessionMode::new(id.clone(), id.clone()))
            .collect();
        Some(SessionModeState::new(current, available))
    }

    /// The session's current `session/cancel` count, captured by a turn when it
    /// starts so it can tell an earlier cancel from one aimed at it.
    pub(crate) fn cancel_count(&self, session_id: &str) -> u64 {
        self.session_cancels.get(session_id).copied().unwrap_or(0)
    }

    /// True once a `session/cancel` for this session has arrived since `start`,
    /// the count captured when the turn began. Non-consuming, so concurrently parked
    /// turns each see the same cancel and a later turn starting at a higher `start`
    /// does not inherit it.
    pub(crate) fn cancelled_since(&self, session_id: &str, start: u64) -> bool {
        self.cancel_count(session_id) > start
    }

    pub(crate) fn client_advertised_subagents(&self) -> bool {
        self.client_capabilities
            .as_ref()
            .is_some_and(|caps| caps.subagents.is_some())
    }

    pub(crate) fn client_advertised_config_options(&self) -> bool {
        self.client_capabilities
            .as_ref()
            .and_then(|caps| caps.session.as_ref())
            .and_then(|session| session.config_options.as_ref())
            .is_some()
    }

    pub(crate) fn config_options(&self, session_id: &str) -> Option<Vec<SessionConfigOption>> {
        if self.args.model_config_option.is_none()
            && self.args.config_option_select.is_empty()
            && self.args.config_option_boolean.is_empty()
        {
            return None;
        }
        if self.args.require_client_config_options && !self.client_advertised_config_options() {
            return None;
        }
        let mut options = Vec::new();
        if let Some(model) = self.args.model_config_option.as_ref() {
            let current = self
                .applied_value_id(session_id, &self.args.model_config_option_id)
                .unwrap_or_else(|| model.clone());
            options.push(
                SessionConfigOption::select(
                    self.args.model_config_option_id.clone(),
                    "Model",
                    current,
                    vec![SessionConfigSelectOption::new(model.clone(), model.clone())],
                )
                .category(SessionConfigOptionCategory::Model),
            );
        }
        let overrides = self.select_overrides_for_model(self.applied_model_value(session_id));
        let mut advertised_select_ids = Vec::new();
        for spec in &self.args.config_option_select {
            let Some((id, category, current, values)) = parse_select_spec(spec) else {
                continue;
            };
            let (category, current, values) = overrides
                .iter()
                .find_map(|(override_id, category, current, values)| {
                    (override_id == &id)
                        .then(|| (category.clone(), current.clone(), values.clone()))
                })
                .unwrap_or((category, current, values));
            advertised_select_ids.push(id.clone());
            options.push(self.select_option(session_id, id, category, current, values));
        }
        // An override naming an id no `--config-option-select` declares is advertised on its own,
        // so a mistyped id fails the asserting test visibly instead of vanishing.
        for (id, category, current, values) in overrides {
            if advertised_select_ids.contains(&id) {
                continue;
            }
            options.push(self.select_option(session_id, id, category, current, values));
        }
        for spec in &self.args.config_option_boolean {
            let Some((id, category, default)) = parse_boolean_spec(spec) else {
                continue;
            };
            let current = match self
                .config_option_values
                .get(&(session_id.to_owned(), id.clone()))
            {
                Some(SessionConfigOptionValue::Boolean { value }) => *value,
                _ => default,
            };
            options.push(SessionConfigOption::boolean(id.clone(), id, current).category(category));
        }
        Some(options)
    }

    /// The session's current model value: what `session/set_config_option` applied, else the
    /// advertised default from `--model-config-option`.
    fn applied_model_value(&self, session_id: &str) -> Option<String> {
        self.applied_value_id(session_id, &self.args.model_config_option_id)
            .or_else(|| self.args.model_config_option.clone())
    }

    /// The `--config-option-select-for-model` entries that apply while `model` is the applied
    /// model, parsed into the same shape `--config-option-select` yields.
    fn select_overrides_for_model(
        &self,
        model: Option<String>,
    ) -> Vec<(
        String,
        Option<SessionConfigOptionCategory>,
        String,
        Vec<String>,
    )> {
        let Some(model) = model else {
            return Vec::new();
        };
        self.args
            .config_option_select_for_model
            .iter()
            .filter_map(|spec| {
                let (spec_model, select_spec) = spec.split_once('=')?;
                (spec_model == model).then_some(select_spec)
            })
            .filter_map(parse_select_spec)
            .collect()
    }

    /// One advertised select, with a value applied on this session outranking the spec's default.
    fn select_option(
        &self,
        session_id: &str,
        id: String,
        category: Option<SessionConfigOptionCategory>,
        current: String,
        values: Vec<String>,
    ) -> SessionConfigOption {
        let current = self.applied_value_id(session_id, &id).unwrap_or(current);
        SessionConfigOption::select(
            id.clone(),
            id,
            current,
            values
                .into_iter()
                .map(|value| SessionConfigSelectOption::new(value.clone(), value))
                .collect::<Vec<_>>(),
        )
        .category(category)
    }

    fn applied_value_id(&self, session_id: &str, id: &str) -> Option<String> {
        match self
            .config_option_values
            .get(&(session_id.to_owned(), id.to_owned()))
        {
            Some(SessionConfigOptionValue::ValueId { value }) => Some(value.0.to_string()),
            _ => None,
        }
    }
}

/// `<id>[@<category>]=<current>:<v1>,<v2>,...`
fn parse_select_spec(
    spec: &str,
) -> Option<(
    String,
    Option<SessionConfigOptionCategory>,
    String,
    Vec<String>,
)> {
    let (head, rest) = spec.split_once('=')?;
    let (id, category) = parse_id_and_category(head);
    let (current, values) = rest.split_once(':')?;
    let values: Vec<String> = values.split(',').map(str::to_owned).collect();
    Some((id, category, current.to_owned(), values))
}

/// `<id>[@<category>]=<true|false>`. A typo'd value yields `None` so the option is skipped and the
/// asserting test fails visibly, rather than silently defaulting to `false`.
fn parse_boolean_spec(spec: &str) -> Option<(String, Option<SessionConfigOptionCategory>, bool)> {
    let (head, value) = spec.split_once('=')?;
    let (id, category) = parse_id_and_category(head);
    let default = match value {
        "true" => true,
        "false" => false,
        _ => return None,
    };
    Some((id, category, default))
}

fn parse_id_and_category(head: &str) -> (String, Option<SessionConfigOptionCategory>) {
    let Some((id, category)) = head.split_once('@') else {
        return (head.to_owned(), None);
    };
    if category.is_empty() {
        return (id.to_owned(), None);
    }
    (
        id.to_owned(),
        serde_json::from_value(serde_json::Value::String(category.to_owned())).ok(),
    )
}

pub(crate) type SharedState = Arc<Mutex<PlaceboState>>;

fn env_assertion_title(args: &AcpArgs) -> String {
    let mut failures = Vec::new();
    for name in &args.assert_env_absent {
        if std::env::var_os(name).is_some() {
            failures.push(format!("env leaked: {name}"));
        }
    }
    for name in &args.assert_env_present {
        if std::env::var_os(name).is_none() {
            failures.push(format!("env missing: {name}"));
        }
    }
    for [name, value] in args.assert_env_not_equals.as_chunks::<2>().0 {
        if std::env::var_os(name).as_deref() == Some(std::ffi::OsStr::new(value)) {
            failures.push(format!("env override: {name}"));
        }
    }
    for [name, value] in args.assert_env_equals.as_chunks::<2>().0 {
        let actual = std::env::var(name).ok();
        if actual.as_deref() != Some(value.as_str()) {
            failures.push(format!("env mismatch: {name}={actual:?}"));
        }
    }
    for [name, prefix] in args.assert_env_prefix.as_chunks::<2>().0 {
        let actual = std::env::var(name).ok();
        if !actual
            .as_deref()
            .is_some_and(|actual| actual.starts_with(prefix.as_str()))
        {
            failures.push(format!("env prefix mismatch: {name}={actual:?}"));
        }
    }
    if args.assert_env_absent.is_empty()
        && args.assert_env_present.is_empty()
        && args.assert_env_not_equals.is_empty()
        && args.assert_env_equals.is_empty()
        && args.assert_env_prefix.is_empty()
    {
        "ACP placebo agent".to_owned()
    } else if failures.is_empty() {
        "env assertions passed".to_owned()
    } else {
        failures.join(", ")
    }
}
