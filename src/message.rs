//! The message file format: one JSON object per file.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Message {
    /// UUIDv7: unique and sortable by creation time.
    pub id: String,
    pub from: String,
    pub to: String,
    pub created_at: DateTime<Utc>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<String>,
    /// Caller idempotency key: a repeat send with the same key to the same
    /// inbox is a no-op.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expects_reply: bool,
}

pub fn new_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_optional_fields() {
        let m = Message {
            id: new_id(),
            from: "a".into(),
            to: "b".into(),
            created_at: Utc::now(),
            body: "hi".into(),
            thread: None,
            in_reply_to: None,
            key: None,
            expects_reply: false,
        };
        let s = serde_json::to_string(&m).unwrap();
        assert!(!s.contains("thread"));
        assert!(!s.contains("expects_reply"));
        let back: Message = serde_json::from_str(&s).unwrap();
        assert_eq!(back, m);
    }

    #[test]
    fn ids_sort_by_time() {
        let a = new_id();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = new_id();
        assert!(a < b);
    }
}
