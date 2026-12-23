CREATE TABLE IF NOT EXISTS echo_exec_execution (
    execution_id TEXT PRIMARY KEY NOT NULL CHECK (length(execution_id)>0),
    scope_id TEXT NOT NULL CHECK (length(scope_id)>0),
    parent_execution_id TEXT,
    producer_epoch TEXT NOT NULL CHECK (length(producer_epoch)>0),
    kind TEXT NOT NULL CHECK (kind IN ('model','tool','command_cell','subagent')),
    status TEXT NOT NULL CHECK (status IN ('admitted','running','settled','cancelled','unknown')),
    terminal_reason TEXT,
    revision INTEGER NOT NULL CHECK (revision>0),
    started_at TEXT,
    ended_at TEXT,
    payload_ref TEXT,
    CHECK (parent_execution_id IS NULL OR parent_execution_id<>execution_id),
    CHECK ((status IN ('admitted','running') AND terminal_reason IS NULL AND ended_at IS NULL)
        OR (status IN ('settled','cancelled','unknown') AND terminal_reason IS NOT NULL AND ended_at IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS idx_exec_recovery ON echo_exec_execution(scope_id,status,producer_epoch,execution_id)
    WHERE status IN ('admitted','running');
CREATE INDEX IF NOT EXISTS idx_exec_parent ON echo_exec_execution(scope_id,parent_execution_id) WHERE parent_execution_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS echo_exec_lease (
    lease_id TEXT PRIMARY KEY NOT NULL,
    execution_id TEXT UNIQUE NOT NULL REFERENCES echo_exec_execution(execution_id) ON DELETE CASCADE,
    owner_kind TEXT NOT NULL CHECK (owner_kind IN ('process','agent','subagent','command_cell')),
    owner_epoch TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('active','released','retained_unknown')),
    cancel_requested INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0,1)),
    created_at TEXT NOT NULL,
    released_at TEXT,
    CHECK ((state='released')=(released_at IS NOT NULL))
);
CREATE TABLE IF NOT EXISTS echo_exec_tool_call (
    execution_id TEXT PRIMARY KEY NOT NULL REFERENCES echo_exec_execution(execution_id) ON DELETE CASCADE,
    invocation_id TEXT NOT NULL,
    tool_name TEXT NOT NULL,
    arguments_ref TEXT NOT NULL,
    result_ref TEXT,
    effect_state TEXT NOT NULL CHECK (effect_state IN ('pending','confirmed','not_applied','unknown')),
    status TEXT NOT NULL,
    started_at TEXT,
    ended_at TEXT,
    CHECK (status IN ('admitted','running','succeeded','failed','cancelled','timed_out','interrupted','unknown')),
    CHECK ((status IN ('admitted','running'))=(ended_at IS NULL)),
    CHECK ((effect_state='pending')=(ended_at IS NULL))
);
CREATE TABLE IF NOT EXISTS echo_exec_output_chunk (
    execution_id TEXT NOT NULL REFERENCES echo_exec_execution(execution_id) ON DELETE CASCADE,
    stream_id TEXT NOT NULL CHECK (length(stream_id)>0),
    position BLOB NOT NULL CHECK (typeof(position)='blob' AND length(position)=8),
    byte_offset INTEGER NOT NULL CHECK (byte_offset>=0),
    content_ref TEXT NOT NULL REFERENCES echo_agent_content_blob(content_id),
    byte_length INTEGER NOT NULL CHECK (byte_length>=0 AND byte_length<=16384),
    is_terminal INTEGER NOT NULL CHECK (is_terminal IN (0,1)),
    PRIMARY KEY (execution_id,stream_id,position)
);
CREATE TABLE IF NOT EXISTS echo_exec_command_cell (
    execution_id TEXT PRIMARY KEY NOT NULL REFERENCES echo_exec_execution(execution_id) ON DELETE CASCADE,
    cell_id TEXT UNIQUE NOT NULL,
    command_kind TEXT NOT NULL,
    phase TEXT NOT NULL,
    exit_code INTEGER,
    signal INTEGER,
    total_output_bytes INTEGER NOT NULL DEFAULT 0 CHECK(total_output_bytes>=0),
    terminal_cause TEXT,
    snapshot_ref TEXT REFERENCES echo_agent_content_blob(content_id),
    CHECK ((terminal_cause IS NULL OR terminal_cause='owner_lost')=(snapshot_ref IS NULL))
);
