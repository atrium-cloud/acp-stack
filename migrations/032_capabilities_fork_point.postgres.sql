-- v0.1.21 retired the `acp-stack` fork point dialect; snapshots captured before it no longer parse.
UPDATE agent_capabilities
SET capabilities_json = capabilities_json - 'fork_point'
WHERE capabilities_json ->> 'fork_point' = 'acp-stack';
