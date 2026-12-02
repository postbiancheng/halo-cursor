//! Protobuf field numbers used by the Cursor agent protocol.
//!
//! Requirement 7.1: every field number lives here with a name that says what it
//! carries. Call sites read `proto_fields::RUN_STATE` instead of a bare `1`, so a
//! protocol change touches one table instead of a dozen literals that happen to
//! share the same digit.
//!
//! Numbers are grouped by the message they belong to. Where the upstream reuses
//! a number in two messages, each gets its own constant: the number alone is
//! meaningless without its message.

// ---- Tool definition (agent tool schema sent to the model) ----
pub const TOOL_NAME: u32 = 1;
pub const TOOL_DESCRIPTION: u32 = 2;
pub const TOOL_SCHEMA: u32 = 3;
pub const TOOL_NAMESPACE: u32 = 4;
pub const TOOL_NAME_ALIAS: u32 = 5;
pub const TOOL_SCHEMA_TEXT: u32 = 6;

// ---- Environment block ----
pub const ENV_OS: u32 = 1;
pub const ENV_CWD: u32 = 2;
pub const ENV_TIMEZONE: u32 = 10;

// ---- Run context / MCP ----
pub const RC_ENVIRONMENT: u32 = 4;
pub const RC_TOOLS: u32 = 7;
pub const MCP_TOOL: u32 = 1;

// ---- Conversation state ----
pub const STATE_BLOB: u32 = 1;
pub const STATE_TURN: u32 = 8;
pub const STATE_MODE: u32 = 10;
pub const STATE_CLIENT: u32 = 22;

// ---- User turn ----
pub const USER_TEXT: u32 = 1;
pub const USER_ID: u32 = 2;
pub const USER_KIND: u32 = 4;
pub const TURN_USER: u32 = 1;
pub const TURN_ID: u32 = 10;
pub const TURN_WRAPPER: u32 = 1;

// ---- Model selection ----
pub const DETAILS_MODEL: u32 = 1;
pub const DETAILS_MODEL_SLUG: u32 = 3;
pub const DETAILS_MODEL_DISPLAY: u32 = 4;
pub const DETAILS_MAX_MODE: u32 = 7;
pub const REQUESTED_MODEL: u32 = 1;
pub const REQUESTED_MAX_MODE: u32 = 2;
pub const REQUESTED_PARAM: u32 = 3;
pub const PARAM_ID: u32 = 1;
pub const PARAM_VALUE: u32 = 2;

// ---- Run request ----
pub const RUN_STATE: u32 = 1;
pub const RUN_ACTION: u32 = 2;
pub const RUN_MODEL_DETAILS: u32 = 3;
pub const RUN_MCP: u32 = 4;
pub const RUN_CONVERSATION: u32 = 5;
pub const RUN_REQUESTED_MODEL: u32 = 9;
pub const RUN_MODE: u32 = 19;
pub const RUN_STREAM: u32 = 37;
pub const RUN_WRAPPER: u32 = 1;
pub const ACTION_RUN: u32 = 2;
pub const ACTION_RUN_CONTEXT: u32 = 2;

// ---- BidiAppend envelope ----
pub const APPEND_DATA: u32 = 1;
pub const APPEND_REQUEST_ID: u32 = 2;
pub const APPEND_SEQ: u32 = 3;

// ---- Open request ----
pub const OPEN_REQUEST_ID: u32 = 1;

// ---- Heartbeat ----
pub const HEARTBEAT_PAYLOAD: u32 = 7;

// ---- Downstream stream messages ----
pub const MSG_UPDATE: u32 = 1;
pub const MSG_EXEC: u32 = 2;
pub const MSG_KV: u32 = 4;

// ---- Stream update variants ----
pub const UPDATE_TEXT: u32 = 1;
pub const UPDATE_TOOL_STARTED: u32 = 2;
pub const UPDATE_TOOL_COMPLETED: u32 = 3;
pub const UPDATE_REASONING: u32 = 4;
pub const UPDATE_TOOL_WRITING: u32 = 7;
pub const UPDATE_TURN_ENDED: u32 = 14;
pub const UPDATE_TOOL_COUNT: u32 = 27;
pub const UPDATE_USAGE: u32 = 31;
/// Keep-alive update: an update carrying only this field means "still alive".
pub const UPDATE_HEARTBEAT: u32 = 13;

// ---- Text / tool event payloads ----
pub const TEXT_CONTENT: u32 = 1;
pub const TOOL_EVENT_ID: u32 = 1;
/// Field 1 of the tool-count update carries the number of calls to expect.
pub const TOOL_COUNT_VALUE: u32 = 1;

// ---- Usage ----
pub const USAGE_INPUT: u32 = 1;
pub const USAGE_OUTPUT: u32 = 2;
pub const USAGE_CACHE_READ: u32 = 3;
pub const USAGE_CACHE_WRITE: u32 = 4;
pub const USAGE_REASONING: u32 = 5;

// ---- Exec ----
pub const EXEC_ID: u32 = 1;
pub const EXEC_ENVIRONMENT: u32 = 10;
pub const EXEC_TOOL_CALL: u32 = 11;
pub const EXEC_CALL_ID: u32 = 15;
pub const EXEC_MCP: u32 = 36;

// ---- Tool call ----
pub const CALL_NAME: u32 = 1;
pub const CALL_ARGUMENTS: u32 = 2;
pub const CALL_ID: u32 = 3;
pub const CALL_NAMESPACE: u32 = 5;

// ---- Key-value side channel ----
pub const KV_ID: u32 = 1;
pub const KV_GET: u32 = 2;
pub const KV_EXISTS: u32 = 3;
pub const KV_KEY: u32 = 1;
pub const KV_RESULT: u32 = 1;
pub const KV_RESULT_ERROR: u32 = 2;
pub const KV_ERROR_MESSAGE: u32 = 1;
pub const KV_REPLY: u32 = 3;
pub const KV_REPLY_ID: u32 = 1;
pub const KV_REPLY_BODY: u32 = 2;
/// Empty body meaning "this key exists"; field 3 of the KV reply.
pub const KV_REPLY_EXISTS: u32 = 3;

// ---- Exec replies ----
pub const EXEC_REPLY: u32 = 5;
pub const EXEC_REPLY_CLOSE: u32 = 1;
pub const EXEC_REPLY_UNAVAILABLE: u32 = 2;
pub const EXEC_REPLY_ID: u32 = 1;
pub const EXEC_REPLY_TEXT: u32 = 2;

// ---- MCP handshake ----
pub const MCP_SERVER_NAMESPACE: u32 = 1;
pub const MCP_SERVER_NAME: u32 = 2;
pub const MCP_SERVER_TOOLS: u32 = 5;
pub const MCP_SERVER_STATUS: u32 = 7;
pub const MCP_RESULT_WRAPPER: u32 = 1;
pub const MCP_RESULT_INNER: u32 = 1;
