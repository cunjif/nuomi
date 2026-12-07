-- ADR-0045 T1.2: durable MCP server registry.
--
-- Servers are user configuration; tools are a discovery cache used by the
-- pending-approval flow. A newly added server starts pending, and a server
-- whose discovered tool hash changed flips back to pending until approved.

CREATE TABLE IF NOT EXISTS mcp_servers (
    id             TEXT PRIMARY KEY,
    name           TEXT NOT NULL UNIQUE,
    transport      TEXT NOT NULL,
    enabled        INTEGER NOT NULL DEFAULT 1,
    tools_hash     TEXT,
    approval_state TEXT NOT NULL DEFAULT 'pending',
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL,
    CHECK (approval_state IN ('pending', 'approved'))
);

CREATE TABLE IF NOT EXISTS mcp_tools (
    server_id   TEXT NOT NULL REFERENCES mcp_servers(id) ON DELETE CASCADE,
    name        TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    input_schema TEXT NOT NULL DEFAULT '{"type":"object"}',
    annotations TEXT,
    approved    INTEGER NOT NULL DEFAULT 0,
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (server_id, name)
);

CREATE INDEX IF NOT EXISTS idx_mcp_tools_server ON mcp_tools(server_id);
