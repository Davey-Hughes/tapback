//! imsg's JSON payloads as plain data. Every type is lenient: imsg omits fields that do not apply
//! and adds new ones across releases, so unknown fields are ignored and absent optionals are
//! `None` or empty.

use jiff::Timestamp;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

/// Deserializes both an absent field (via `#[serde(default)]`) and an explicit JSON `null` as `T::default()`.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// One entry of `chats.list`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Chat {
    pub id: i64,
    pub guid: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub contact_name: Option<String>,
    pub identifier: String,
    #[serde(default)]
    pub last_message_at: Option<Timestamp>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub is_group: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    pub participants: Vec<String>,
    #[serde(default)]
    pub unread_count: Option<u32>,
}

/// How a live update changed an already-seen message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mutation {
    Edited,
    Unsent,
    /// A `type` from a newer imsg: parsing it keeps the message instead of dropping it.
    #[serde(other)]
    Other,
}

/// A message from history or a `message` notification, including standalone reaction rows.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Message {
    pub id: i64,
    pub chat_id: i64,
    pub guid: String,
    #[serde(default)]
    pub reply_to_guid: Option<String>,
    #[serde(default)]
    pub sender: Option<String>,
    #[serde(default)]
    pub sender_name: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub is_from_me: bool,
    #[serde(default)]
    pub is_read: Option<bool>,
    #[serde(default)]
    pub text: Option<String>,
    pub created_at: Timestamp,
    #[serde(default)]
    pub edited_at: Option<Timestamp>,
    #[serde(default)]
    pub unsent_at: Option<Timestamp>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub attachments: Vec<Attachment>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub reactions: Vec<Reaction>,
    #[serde(default, rename = "type")]
    pub kind: Option<Mutation>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub is_reaction: bool,
    #[serde(default)]
    pub reaction_type: Option<String>,
    #[serde(default)]
    pub reaction_emoji: Option<String>,
    #[serde(default)]
    pub is_reaction_add: Option<bool>,
    #[serde(default)]
    pub reacted_to_guid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Attachment {
    #[serde(default)]
    pub transfer_name: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub total_bytes: Option<u64>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub missing: bool,
    #[serde(default)]
    pub original_path: Option<String>,
}

/// A tapback attached to a message in history.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Reaction {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub emoji: Option<String>,
    /// Empty when imsg leaves it out, so one odd reaction cannot drop the message it is on.
    #[serde(default, deserialize_with = "null_as_default")]
    pub sender: String,
    #[serde(default)]
    pub sender_name: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub is_from_me: bool,
}

/// The `status` result.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Status {
    pub version: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub methods: Vec<String>,
    /// Ready when imsg leaves it out, as an older imsg may: its `methods` then say what it can do,
    /// and one that lacks a method must still fail the startup check.
    #[serde(default, deserialize_with = "null_as_default")]
    pub database: DatabaseStatus,
    /// Available when imsg leaves it out, so a missing block never starts a warm-up poll.
    #[serde(default, deserialize_with = "null_as_default")]
    pub contacts: ContactsStatus,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DatabaseStatus {
    pub ready: bool,
    #[serde(default)]
    pub path: Option<String>,
}

impl Default for DatabaseStatus {
    fn default() -> Self {
        Self {
            ready: true,
            path: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ContactsStatus {
    pub available: bool,
}

impl Default for ContactsStatus {
    fn default() -> Self {
        Self { available: true }
    }
}

/// The `send` result; `id`, `guid`, and `chat_guid` are absent when imsg could not observe them.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SendResult {
    pub ok: bool,
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default)]
    pub guid: Option<String>,
    #[serde(default)]
    pub chat_guid: Option<String>,
}

/// The `message.send_status` result; `status_fields` is absent when the row is not yet indexed.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SendStatusResult {
    #[serde(default, deserialize_with = "null_as_default")]
    pub ok: bool,
    #[serde(default)]
    pub guid: Option<String>,
    #[serde(default)]
    pub send_state: Option<String>,
    #[serde(default)]
    pub service: Option<String>,
    #[serde(default)]
    pub delivered_at: Option<Timestamp>,
    #[serde(default)]
    pub status_fields: Option<SendStatusFields>,
}

/// Delivery and read flags from the Mac's message row inside `message.send_status`.
// The flags mirror imsg's wire fields directly; grouping them would obscure the protocol mapping.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
pub struct SendStatusFields {
    #[serde(default, deserialize_with = "null_as_default")]
    pub is_sent: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    pub is_delivered: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    pub is_finished: bool,
    #[serde(default, deserialize_with = "null_as_default")]
    pub error: i64,
    #[serde(default)]
    pub date_delivered: Option<Timestamp>,
    #[serde(default)]
    pub date_read: Option<Timestamp>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub was_downgraded: bool,
}

/// A JSON-RPC error object. `data` is a string for ordinary errors and an object for delivery
/// failures.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default)]
    pub data: Option<Value>,
}

impl RpcError {
    /// Whether sending again cannot duplicate a delivered message; `None` when imsg did not say.
    #[must_use]
    pub fn retry_safe(&self) -> Option<bool> {
        self.data.as_ref()?.get("retry_safe")?.as_bool()
    }

    /// imsg's verdict on the operation, such as `may_have_completed`.
    #[must_use]
    pub fn disposition(&self) -> Option<&str> {
        self.data.as_ref()?.get("disposition")?.as_str()
    }
}

/// A server-initiated notification, reduced to what the session acts on.
// A notification is matched once and dropped, never stored in bulk, so boxing the message would
// add an allocation for nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Notification {
    Message(Message),
    /// The subscription ended because its buffer filled; resume after this rowid. imsg may leave
    /// it out, and the session then resumes from the newest row it saw.
    Overflow {
        resume_after_rowid: Option<i64>,
    },
    /// Any other method, or a payload that does not parse, by method name.
    Other(String),
}

/// Reads a notification's `params`; never fails, so one odd payload cannot end the stream.
#[must_use]
pub fn parse_notification(method: &str, params: &Value) -> Notification {
    let parsed = match method {
        "message" => params
            .get("message")
            .and_then(|m| Message::deserialize(m).ok())
            .map(Notification::Message),
        "watch.overflow" => Some(Notification::Overflow {
            resume_after_rowid: params.get("resume_after_rowid").and_then(Value::as_i64),
        }),
        _ => None,
    };
    parsed.unwrap_or_else(|| Notification::Other(method.to_owned()))
}

/// The message guid under a reaction's target: imsg prefixes it with the part (`p:0/ABC`).
#[must_use]
pub fn strip_part_prefix(guid: &str) -> &str {
    guid.rsplit('/').next().unwrap_or(guid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(envelope: &str) -> (String, Value) {
        let v: Value = serde_json::from_str(envelope).unwrap();
        (
            v["method"].as_str().unwrap().to_owned(),
            v["params"].clone(),
        )
    }

    fn notification(envelope: &str) -> Notification {
        let (m, p) = params(envelope);
        parse_notification(&m, &p)
    }

    fn history(json: &str) -> Vec<Message> {
        let v: Value = serde_json::from_str(json).unwrap();
        serde_json::from_value(v["messages"].clone()).unwrap()
    }

    #[test]
    fn status_without_blocks_parses_leniently() {
        let status: Status = serde_json::from_str(r#"{"version": "9.9.9"}"#).unwrap();
        assert_eq!(
            status.database,
            DatabaseStatus {
                ready: true,
                path: None
            }
        );
        assert!(status.contacts.available);
        let status: Status =
            serde_json::from_str(r#"{"version": "9.9.9", "database": {"ready": false}}"#).unwrap();
        assert!(!status.database.ready);
        let status: Status =
            serde_json::from_str(r#"{"version": "9.9.9", "contacts": {"available": false}}"#)
                .unwrap();
        assert!(!status.contacts.available);
    }

    #[test]
    fn parses_status_ready() {
        let s: Status =
            serde_json::from_str(include_str!("../../tests/fixtures/status-ready.json")).unwrap();
        assert!(s.database.ready);
        assert!(s.contacts.available);
        assert!(s.methods.iter().any(|m| m == "watch.subscribe"));
    }

    #[test]
    fn parses_status_contacts_pending() {
        let s: Status = serde_json::from_str(include_str!(
            "../../tests/fixtures/status-contacts-pending.json"
        ))
        .unwrap();
        assert!(!s.contacts.available);
    }

    #[test]
    fn parses_chats() {
        let v: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/chats.json")).unwrap();
        let chats: Vec<Chat> = serde_json::from_value(v["chats"].clone()).unwrap();
        assert_eq!(chats.len(), 4);
        assert_eq!(chats[0].unread_count, Some(2));
        assert!(chats[2].is_group);
        assert_eq!(chats[2].display_name.as_deref(), Some(""));
        assert_eq!(chats[3].display_name, None);
        assert!(chats[0].last_message_at.is_some());
    }

    #[test]
    fn parses_history_direct() {
        let msgs = history(include_str!("../../tests/fixtures/history-direct.json"));
        assert_eq!(msgs.len(), 3);
        let from_me: Vec<bool> = msgs.iter().map(|m| m.is_from_me).collect();
        assert_eq!(from_me, [false, true, false]);
        assert_eq!(
            msgs[2].attachments[0].mime_type.as_deref(),
            Some("image/heic")
        );
        assert_eq!(msgs[2].reply_to_guid.as_deref(), Some("MSG-0002"));
        assert!(msgs[2].edited_at.is_some());
        assert_eq!(msgs[1].reactions[0].kind, "like");
    }

    #[test]
    fn reaction_without_sender_keeps_its_message() {
        let mut v: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/history-direct.json")).unwrap();
        let reaction = v["messages"][1]["reactions"][0].as_object_mut().unwrap();
        assert!(reaction.remove("sender").is_some());
        let msgs: Vec<Message> = serde_json::from_value(v["messages"].clone()).unwrap();
        assert_eq!(msgs[1].reactions[0].sender, "");
        assert_eq!(msgs[1].reactions[0].kind, "like");
    }

    #[test]
    fn parses_history_group() {
        let msgs = history(include_str!("../../tests/fixtures/history-group.json"));
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].sender_name.as_deref(), Some("Alex Example"));
        assert_eq!(msgs[1].sender_name, None);
        assert_eq!(msgs[2].reactions[0].emoji.as_deref(), Some("❤️"));
        assert!(msgs[3].unsent_at.is_some());
    }

    #[test]
    fn parses_new_notification() {
        let Notification::Message(m) =
            notification(include_str!("../../tests/fixtures/notify-new.json"))
        else {
            panic!("not a message");
        };
        assert_eq!(m.kind, None);
        assert!(!m.is_reaction);
        assert_eq!(m.text.as_deref(), Some("Running late"));
    }

    #[test]
    fn parses_edited_and_unsent_notifications() {
        let Notification::Message(e) =
            notification(include_str!("../../tests/fixtures/notify-edited.json"))
        else {
            panic!("not a message");
        };
        assert_eq!(e.kind, Some(Mutation::Edited));
        let Notification::Message(u) =
            notification(include_str!("../../tests/fixtures/notify-unsent.json"))
        else {
            panic!("not a message");
        };
        assert_eq!(u.kind, Some(Mutation::Unsent));
        assert!(u.unsent_at.is_some());
    }

    #[test]
    fn unknown_mutation_type_still_parses() {
        let (m, mut p) = params(include_str!("../../tests/fixtures/notify-edited.json"));
        p["message"]["type"] = Value::from("pinned");
        let Notification::Message(msg) = parse_notification(&m, &p) else {
            panic!("not a message");
        };
        assert_eq!(msg.kind, Some(Mutation::Other));
    }

    #[test]
    fn parses_reaction_notification() {
        let Notification::Message(m) =
            notification(include_str!("../../tests/fixtures/notify-reaction.json"))
        else {
            panic!("not a message");
        };
        assert!(m.is_reaction);
        assert_eq!(m.is_reaction_add, Some(true));
        assert_eq!(m.reaction_type.as_deref(), Some("like"));
        assert_eq!(
            strip_part_prefix(m.reacted_to_guid.as_deref().unwrap()),
            "MSG-0002"
        );
    }

    #[test]
    fn parses_overflow_notification() {
        assert_eq!(
            notification(include_str!("../../tests/fixtures/notify-overflow.json")),
            Notification::Overflow {
                resume_after_rowid: Some(9000)
            }
        );
    }

    #[test]
    fn overflow_without_a_rowid_still_parses() {
        assert_eq!(
            parse_notification("watch.overflow", &serde_json::json!({"subscription": 1})),
            Notification::Overflow {
                resume_after_rowid: None
            }
        );
    }

    #[test]
    fn unparseable_or_unknown_notifications_are_other() {
        assert_eq!(
            parse_notification("message", &serde_json::json!({"message": {"id": "x"}})),
            Notification::Other("message".to_owned())
        );
        assert_eq!(
            parse_notification("future.thing", &Value::Null),
            Notification::Other("future.thing".to_owned())
        );
    }

    #[test]
    fn error_data_reads_retry_safe() {
        let e: RpcError =
            serde_json::from_str(include_str!("../../tests/fixtures/error-maybe-sent.json"))
                .unwrap();
        assert_eq!(e.code, -32001);
        assert_eq!(e.retry_safe(), Some(false));
        assert_eq!(e.disposition(), Some("may_have_completed"));
    }

    #[test]
    fn string_error_data_has_no_disposition() {
        let e: RpcError =
            serde_json::from_str(r#"{"code":-32603,"message":"boom","data":"details"}"#).unwrap();
        assert_eq!(e.retry_safe(), None);
        assert_eq!(e.disposition(), None);
    }

    #[test]
    fn parses_send_result() {
        let r: SendResult = serde_json::from_str(r#"{"ok":true}"#).unwrap();
        assert!(r.ok);
        assert_eq!(r.id, None);
        let r: SendResult = serde_json::from_str(r#"{"ok":true,"id":7,"guid":"G"}"#).unwrap();
        assert_eq!(r.id, Some(7));
    }

    #[test]
    fn send_result_parses_optional_chat_guid() {
        let r: SendResult = serde_json::from_str(
            r#"{"ok":true,"id":7,"guid":"G","chat_guid":"iMessage;-;+15555550199"}"#,
        )
        .unwrap();
        assert!(r.ok);
        assert_eq!(r.id, Some(7));
        assert_eq!(r.guid.as_deref(), Some("G"));
        assert_eq!(r.chat_guid.as_deref(), Some("iMessage;-;+15555550199"));

        let r: SendResult = serde_json::from_str(r#"{"ok":true}"#).unwrap();
        assert_eq!(r.chat_guid, None);
    }

    #[test]
    fn ignores_unknown_fields() {
        let mut v: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/notify-new.json")).unwrap();
        v["params"]["message"]["future_field"] = Value::from(1);
        let n = parse_notification("message", &v["params"]);
        assert!(matches!(n, Notification::Message(_)));
    }

    #[test]
    fn strips_part_prefix() {
        assert_eq!(strip_part_prefix("p:0/ABC"), "ABC");
        assert_eq!(strip_part_prefix("ABC"), "ABC");
    }

    #[test]
    fn explicit_json_nulls_deserialize_as_default() {
        let chat: Chat = serde_json::from_str(
            r#"{
                "id": 1,
                "guid": "CHAT-1",
                "identifier": "+15555550101",
                "is_group": null,
                "participants": null
            }"#,
        )
        .unwrap();
        assert!(!chat.is_group);
        assert_eq!(chat.participants, Vec::<String>::new());

        let msg: Message = serde_json::from_str(
            r#"{
                "id": 2,
                "chat_id": 1,
                "guid": "MSG-2",
                "created_at": "2026-12-09T12:00:00.000Z",
                "is_from_me": null,
                "attachments": null,
                "reactions": null,
                "is_reaction": null
            }"#,
        )
        .unwrap();
        assert!(!msg.is_from_me);
        assert_eq!(msg.attachments, []);
        assert_eq!(msg.reactions, []);
        assert!(!msg.is_reaction);

        let att: Attachment = serde_json::from_str(r#"{"missing": null}"#).unwrap();
        assert!(!att.missing);

        let react: Reaction = serde_json::from_str(
            r#"{"id": 3, "type": "like", "sender": null, "is_from_me": null}"#,
        )
        .unwrap();
        assert_eq!(react.sender, "");
        assert!(!react.is_from_me);

        let status: Status = serde_json::from_str(
            r#"{"version": "1.0", "methods": null, "database": null, "contacts": null}"#,
        )
        .unwrap();
        assert_eq!(status.methods, Vec::<String>::new());
        assert_eq!(status.database, DatabaseStatus::default());
        assert_eq!(status.contacts, ContactsStatus::default());
    }

    #[test]
    fn send_status_parses_delivered_read_sms_failed_and_missing_row() {
        let read: SendStatusResult = serde_json::from_str(
            r#"{
                "ok": true, "guid": "MSG-0001", "send_state": "delivered", "service": "iMessage",
                "checked_at": "2026-12-12T12:05:00Z", "delivered_at": "2026-12-12T12:00:05Z",
                "future_extra": 42,
                "status_fields": {
                    "is_sent": true, "is_delivered": true, "is_finished": true,
                    "is_delayed": false, "is_prepared": false, "is_pending_satellite_send": false,
                    "error": 0, "date_delivered": "2026-12-12T12:00:05Z",
                    "date_read": "2026-12-12T12:01:00Z", "was_downgraded": false
                }
            }"#,
        )
        .unwrap();
        assert!(read.ok);
        assert_eq!(read.guid.as_deref(), Some("MSG-0001"));
        assert_eq!(read.send_state.as_deref(), Some("delivered"));
        assert_eq!(read.service.as_deref(), Some("iMessage"));
        assert_eq!(
            read.delivered_at,
            Some("2026-12-12T12:00:05Z".parse().unwrap())
        );
        let fields = read.status_fields.expect("status_fields");
        assert!(fields.is_sent && fields.is_delivered && fields.is_finished);
        assert_eq!(fields.error, 0);
        assert_eq!(
            fields.date_delivered,
            Some("2026-12-12T12:00:05Z".parse().unwrap())
        );
        assert_eq!(
            fields.date_read,
            Some("2026-12-12T12:01:00Z".parse().unwrap())
        );
        assert!(!fields.was_downgraded);

        let sms: SendStatusResult = serde_json::from_str(
            r#"{"ok": true, "guid": "MSG-0002", "send_state": "sent", "service": "SMS",
                "status_fields": {"is_sent": true, "is_delivered": false, "is_finished": true,
                "error": 0, "date_delivered": null, "date_read": null, "was_downgraded": true}}"#,
        )
        .unwrap();
        assert!(sms.status_fields.as_ref().unwrap().was_downgraded);

        let failed: SendStatusResult = serde_json::from_str(
            r#"{"ok": true, "guid": "MSG-0003", "send_state": "failed", "service": "iMessage",
                "status_fields": {"is_sent": false, "is_delivered": false, "is_finished": true, "error": 22}}"#,
        )
        .unwrap();
        assert_eq!(failed.send_state.as_deref(), Some("failed"));
        assert_eq!(failed.status_fields.as_ref().unwrap().error, 22);

        let missing: SendStatusResult = serde_json::from_str(
            r#"{"ok": true, "guid": "MSG-1", "send_state": "pending", "service": null,
                "checked_at": "2026-12-12T00:00:00Z", "status_fields": null}"#,
        )
        .unwrap();
        assert!(missing.ok);
        assert_eq!(missing.send_state.as_deref(), Some("pending"));
        assert_eq!(missing.service, None);
        assert_eq!(missing.status_fields, None);

        let nulls: SendStatusResult = serde_json::from_str(
            r#"{"ok": null, "status_fields": {"is_sent": null, "is_delivered": null,
                "is_finished": null, "error": null, "date_delivered": null,
                "date_read": null, "was_downgraded": null}}"#,
        )
        .unwrap();
        assert!(!nulls.ok);
        let nf = nulls.status_fields.expect("null status_fields object");
        assert!(!nf.is_sent && !nf.is_delivered && !nf.is_finished && !nf.was_downgraded);
        assert_eq!(nf.error, 0);
        assert_eq!(nf.date_delivered, None);
        assert_eq!(nf.date_read, None);
    }
}
