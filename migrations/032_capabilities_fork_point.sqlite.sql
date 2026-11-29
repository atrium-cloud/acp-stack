-- v0.1.21 retired the `acp-stack` fork point dialect; snapshots captured before it no longer parse.
UPDATE agent_capabilities
SET capabilities_json = json_remove(capabilities_json, '$.fork_point')
WHERE json_extract(capabilities_json, '$.fork_point') = 'acp-stack';
