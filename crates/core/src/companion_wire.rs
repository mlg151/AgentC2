//! JSON wire shapes for the deployed `/api/v1/socket` companion protocol.
//! Authentication, authorization, and operation-specific validation are separate.
//! Do not hash reserialized `args` for v1 deduplication: the deployed ledger
//! hashes `JSON.stringify([method, args])`, which preserves JS property order.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SOCKET_PATH: &str = "/api/v1/socket";
pub const MAX_MESSAGE_BYTES: usize = 1_100_000;
const MAX_ARGS: usize = 6;

#[derive(Clone, Debug, Deserialize)]
pub struct Request {
    pub id: String,
    pub method: String,
    pub args: Vec<Value>,
}

#[derive(Debug)]
pub struct InvalidRequest {
    pub id: Option<String>,
}

impl Request {
    pub fn parse(bytes: &[u8]) -> Result<Self, InvalidRequest> {
        let uncorrelated = || InvalidRequest { id: None };
        if bytes.len() > MAX_MESSAGE_BYTES {
            return Err(uncorrelated());
        }
        let value: Value = serde_json::from_slice(bytes).map_err(|_| uncorrelated())?;
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| {
                (1..=100).contains(&id.len())
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
            })
            .ok_or_else(uncorrelated)?
            .to_owned();
        if value
            .get("args")
            .and_then(Value::as_array)
            .is_none_or(|args| args.len() > MAX_ARGS)
        {
            return Err(InvalidRequest { id: Some(id) });
        }
        serde_json::from_value(value).map_err(|_| InvalidRequest { id: Some(id) })
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum Message<'a, T> {
    Reply {
        id: &'a str,
        // JavaScript void operations omit result; explicit null is distinct.
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<T>,
    },
    Error {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<&'a str>,
        error: &'a str,
    },
    Event {
        event: &'a str,
        value: T,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalState {
    pub id: String,
    pub cols: u16,
    pub rows: u16,
    pub controller: Option<Controller>,
    pub can_control: bool,
    pub exit_code: Option<i32>,
    pub connection: Connection,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Controller {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Connection {
    Connecting,
    Connected,
    Reconnecting,
    Exited,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct TerminalSnapshot {
    pub text: String,
    pub sequence: u64,
    pub state: TerminalState,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct TerminalData {
    pub id: String,
    pub data: String,
    pub sequence: u64,
}
