use crate::{
    api, format_clock_12h, format_message_time, participants, valid_server, AdminChannelFilter,
    AdminChannelRow, AdminInviteRow, AdminMemberRow, AdminMessageRow, ApiError, Member, Message,
    Session, State,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;

pub(crate) const MAX_CHANNEL_NAME_LEN: usize = 32;
pub(crate) const MAX_CHANNEL_POSITION: i32 = 10_000;
pub(crate) const MAX_TOKEN_LEN: usize = 512;

fn deserialize_sqlite_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum IntOrBool {
        Bool(bool),
        Int(i64),
    }
    match IntOrBool::deserialize(deserializer)? {
        IntOrBool::Bool(b) => Ok(b),
        IntOrBool::Int(i) => Ok(i != 0),
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AdminChannel {
    pub id: String,
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub position: i32,
    #[serde(default, deserialize_with = "deserialize_sqlite_bool")]
    pub archived: bool,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AdminMember {
    pub id: String,
    pub name: String,
    pub role: String,
    #[serde(default, deserialize_with = "deserialize_sqlite_bool")]
    pub revoked: bool,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AdminInvite {
    pub id: i64,
    #[serde(default, deserialize_with = "deserialize_sqlite_bool")]
    pub used: bool,
    #[serde(default, deserialize_with = "deserialize_sqlite_bool")]
    pub revoked: bool,
    #[serde(default)]
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub created_at: Option<u64>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct AdminState {
    #[serde(default)]
    pub channels: Vec<AdminChannel>,
    #[serde(default)]
    pub members: Vec<AdminMember>,
    #[serde(default)]
    pub invites: Vec<AdminInvite>,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default)]
    pub voice_configured: bool,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CreatedInvite {
    pub invite: String,
    pub expires_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InviteStatus {
    Available,
    Used,
    Revoked,
    Expired,
}

impl InviteStatus {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Available => "Available",
            Self::Used => "Used",
            Self::Revoked => "Revoked",
            Self::Expired => "Expired",
        }
    }

    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Used => "used",
            Self::Revoked => "revoked",
            Self::Expired => "expired",
        }
    }
}

pub(crate) fn is_admin(me: &Member) -> bool {
    me.role == "admin"
}

pub(crate) fn require_admin(me: &Member) -> Result<(), ApiError> {
    if is_admin(me) {
        Ok(())
    } else {
        Err(ApiError::forbidden("Parent access required."))
    }
}

pub(crate) fn validate_parent_token(token: &str) -> Result<String, ApiError> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err(ApiError::client("Enter your parent admin token."));
    }
    if trimmed.len() > MAX_TOKEN_LEN {
        return Err(ApiError::client(
            "Parent token is too long (maximum 512 characters).",
        ));
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_channel_name(name: &str) -> Result<String, ApiError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_CHANNEL_NAME_LEN {
        return Err(ApiError::client(
            "Channel name must be 1–32 characters.".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn validate_channel_kind(kind: &str) -> Result<&'static str, ApiError> {
    match kind {
        "text" => Ok("text"),
        "voice" => Ok("voice"),
        _ => Err(ApiError::client("Choose text or voice.")),
    }
}

pub(crate) fn parse_channel_position(raw: &str) -> Result<i32, ApiError> {
    let value = raw.trim().parse::<i32>().map_err(|_| {
        ApiError::client(format!(
            "Channel order must be a whole number between 0 and {MAX_CHANNEL_POSITION}."
        ))
    })?;
    if !(0..=MAX_CHANNEL_POSITION).contains(&value) {
        return Err(ApiError::client(format!(
            "Channel order must be a whole number between 0 and {MAX_CHANNEL_POSITION}."
        )));
    }
    Ok(value)
}

pub(crate) fn step_channel_position(raw: &str, delta: i32) -> String {
    let current = raw.trim().parse::<i32>().unwrap_or(0);
    current
        .saturating_add(delta)
        .clamp(0, MAX_CHANNEL_POSITION)
        .to_string()
}

pub(crate) fn sign_in_parent(
    client: &reqwest::blocking::Client,
    server: &str,
    token: &str,
) -> Result<(Session, State), ApiError> {
    let server = valid_server(server).map_err(ApiError::client)?;
    let token = validate_parent_token(token)?;
    let session = Session { server, token };
    sign_in_parent_session(client, session)
}

pub(crate) fn sign_in_parent_session(
    client: &reqwest::blocking::Client,
    session: Session,
) -> Result<(Session, State), ApiError> {
    let value = api(client, &session, "/api/state", None).map_err(|err| {
        if err.is_unauthorized() {
            ApiError::with_status(401, "Invalid parent token. Check WALKIE_ADMIN_TOKEN.")
        } else {
            err
        }
    })?;
    let state: State =
        serde_json::from_value(value).map_err(|_| ApiError::client("Unexpected server state."))?;
    if !is_admin(&state.me) {
        return Err(ApiError::forbidden(
            "That token does not have parent access.",
        ));
    }
    Ok((session, state))
}

pub(crate) fn fetch_admin_state(
    client: &reqwest::blocking::Client,
    session: &Session,
    me: &Member,
) -> Result<AdminState, ApiError> {
    require_admin(me)?;
    let value = api(client, session, "/api/admin/state", None)?;
    serde_json::from_value(value).map_err(|_| ApiError::client("Unexpected admin server state."))
}

pub(crate) fn create_channel(
    client: &reqwest::blocking::Client,
    session: &Session,
    me: &Member,
    name: &str,
    kind: &str,
) -> Result<AdminChannel, ApiError> {
    require_admin(me)?;
    let name = validate_channel_name(name)?;
    let kind = validate_channel_kind(kind)?;
    let value = api(
        client,
        session,
        "/api/admin/channels/create",
        Some(json!({ "name": name, "kind": kind })),
    )?;
    serde_json::from_value(value).map_err(|_| ApiError::client("Unexpected channel response."))
}

pub(crate) fn update_channel(
    client: &reqwest::blocking::Client,
    session: &Session,
    me: &Member,
    id: &str,
    name: Option<&str>,
    position: Option<i32>,
    archived: Option<bool>,
) -> Result<(), ApiError> {
    require_admin(me)?;
    let id = id.trim();
    if id.is_empty() || id.len() > 32 {
        return Err(ApiError::client("Invalid channel ID."));
    }
    let mut payload = serde_json::Map::new();
    payload.insert("id".into(), json!(id));
    if let Some(name) = name {
        let name = validate_channel_name(name)?;
        payload.insert("name".into(), json!(name));
    }
    if let Some(position) = position {
        if !(0..=MAX_CHANNEL_POSITION).contains(&position) {
            return Err(ApiError::client(format!(
                "Channel order must be a whole number between 0 and {MAX_CHANNEL_POSITION}."
            )));
        }
        payload.insert("position".into(), json!(position));
    }
    if let Some(archived) = archived {
        payload.insert("archived".into(), json!(archived));
    }
    api(
        client,
        session,
        "/api/admin/channels/update",
        Some(serde_json::Value::Object(payload)),
    )?;
    Ok(())
}

pub(crate) fn create_invite(
    client: &reqwest::blocking::Client,
    session: &Session,
    me: &Member,
) -> Result<CreatedInvite, ApiError> {
    require_admin(me)?;
    let value = api(client, session, "/api/admin/invites", Some(json!({})))?;
    serde_json::from_value(value).map_err(|_| ApiError::client("Unexpected invitation response."))
}

pub(crate) fn revoke_invite(
    client: &reqwest::blocking::Client,
    session: &Session,
    me: &Member,
    id: i64,
) -> Result<(), ApiError> {
    require_admin(me)?;
    api(
        client,
        session,
        "/api/admin/revoke-invite",
        Some(json!({ "id": id })),
    )?;
    Ok(())
}

pub(crate) fn revoke_member(
    client: &reqwest::blocking::Client,
    session: &Session,
    me: &Member,
    member_id: &str,
) -> Result<(), ApiError> {
    require_admin(me)?;
    let member_id = member_id.trim();
    if member_id.is_empty() {
        return Err(ApiError::client("Invalid member ID."));
    }
    if member_id == "parent" {
        return Err(ApiError::client(
            "Cannot revoke parent; rotate the admin token instead.",
        ));
    }
    api(
        client,
        session,
        "/api/admin/revoke",
        Some(json!({ "member_id": member_id })),
    )?;
    Ok(())
}

pub(crate) fn delete_message(
    client: &reqwest::blocking::Client,
    session: &Session,
    me: &Member,
    message_id: i64,
) -> Result<(), ApiError> {
    require_admin(me)?;
    api(
        client,
        session,
        "/api/admin/delete-message",
        Some(json!({ "message_id": message_id })),
    )?;
    Ok(())
}

pub(crate) fn invite_status(invite: &AdminInvite, now_secs: u64) -> InviteStatus {
    if invite.used {
        InviteStatus::Used
    } else if invite.revoked {
        InviteStatus::Revoked
    } else if invite.expires_at.is_some_and(|exp| exp <= now_secs) {
        InviteStatus::Expired
    } else {
        InviteStatus::Available
    }
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[cfg(unix)]
fn local_month_day_time(unix_secs: u64) -> Option<(u8, u8, u8, u8)> {
    let secs = libc::time_t::try_from(unix_secs).ok()?;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ptr = unsafe { libc::localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
        return None;
    }
    let month = u8::try_from(tm.tm_mon).ok().filter(|&m| m < 12)?;
    let day = u8::try_from(tm.tm_mday)
        .ok()
        .filter(|&d| (1..=31).contains(&d))?;
    let hour = u8::try_from(tm.tm_hour).ok().filter(|&h| h < 24)?;
    let minute = u8::try_from(tm.tm_min).ok().filter(|&m| m < 60)?;
    Some((month, day, hour, minute))
}

#[cfg(not(unix))]
fn local_month_day_time(_unix_secs: u64) -> Option<(u8, u8, u8, u8)> {
    None
}

pub(crate) fn format_expiry_timestamp(unix_secs: u64) -> String {
    match local_month_day_time(unix_secs) {
        Some((month, day, hour, minute)) => format!(
            "{} {} · {}",
            MONTHS[usize::from(month)],
            day,
            format_clock_12h(hour, minute)
        ),
        None => format_message_time(unix_secs),
    }
}

pub(crate) fn format_invite_expiry(expires_at: Option<u64>) -> String {
    match expires_at {
        Some(ts) if ts > 0 => format!("Expires {}", format_expiry_timestamp(ts)),
        _ => "Legacy code · no expiry".into(),
    }
}

pub(crate) fn sorted_channels(channels: &[AdminChannel]) -> (Vec<AdminChannel>, Vec<AdminChannel>) {
    let mut active: Vec<AdminChannel> = channels.iter().filter(|c| !c.archived).cloned().collect();
    let mut archived: Vec<AdminChannel> = channels.iter().filter(|c| c.archived).cloned().collect();
    active.sort_by(|a, b| a.position.cmp(&b.position).then_with(|| a.id.cmp(&b.id)));
    archived.sort_by(|a, b| a.position.cmp(&b.position).then_with(|| a.id.cmp(&b.id)));
    (active, archived)
}

pub(crate) fn build_admin_channel_rows(
    channels: &[AdminChannel],
) -> (Vec<AdminChannelRow>, Vec<AdminChannelRow>) {
    let (active, archived) = sorted_channels(channels);
    let to_row = |c: AdminChannel| AdminChannelRow {
        id: c.id.into(),
        name: c.name.into(),
        kind: c.kind.into(),
        position: c.position,
        archived: c.archived,
    };
    (
        active.into_iter().map(to_row).collect(),
        archived.into_iter().map(to_row).collect(),
    )
}

pub(crate) fn build_admin_channel_filters(channels: &[AdminChannel]) -> Vec<AdminChannelFilter> {
    let (active, archived) = sorted_channels(channels);
    let mut filters = Vec::with_capacity(1 + active.len() + archived.len());
    filters.push(AdminChannelFilter {
        id: "".into(),
        label: "All channels".into(),
    });
    for c in active {
        filters.push(AdminChannelFilter {
            id: c.id.into(),
            label: if c.kind == "voice" {
                c.name.into()
            } else {
                format!("#{}", c.name).into()
            },
        });
    }
    for c in archived {
        filters.push(AdminChannelFilter {
            id: c.id.into(),
            label: format!("{} (archived)", c.name).into(),
        });
    }
    filters
}

pub(crate) fn build_admin_member_rows(
    members: &[AdminMember],
) -> (Vec<AdminMemberRow>, Vec<AdminMemberRow>) {
    let mut approved = Vec::new();
    let mut revoked = Vec::new();
    for m in members {
        let row = AdminMemberRow {
            id: m.id.clone().into(),
            name: m.name.clone().into(),
            initials: participants::initials(&m.name).into(),
            role_label: if m.revoked {
                "Access removed".into()
            } else if m.role == "admin" {
                "Server owner".into()
            } else {
                "Member".into()
            },
            is_admin: m.role == "admin",
            revoked: m.revoked,
            can_revoke: !m.revoked && m.id != "parent",
        };
        if m.revoked {
            revoked.push(row);
        } else {
            approved.push(row);
        }
    }
    (approved, revoked)
}

pub(crate) fn build_admin_invite_rows(
    invites: &[AdminInvite],
    now_secs: u64,
) -> Vec<AdminInviteRow> {
    invites
        .iter()
        .map(|inv| {
            let status = invite_status(inv, now_secs);
            AdminInviteRow {
                id: inv.id.to_string().into(),
                title: format!("Invitation #{}", inv.id).into(),
                status_label: status.label().into(),
                status_code: status.code().into(),
                detail: format_invite_expiry(inv.expires_at).into(),
                can_revoke: status == InviteStatus::Available,
            }
        })
        .collect()
}

pub(crate) fn build_admin_message_rows(
    messages: &[Message],
    channels: &[AdminChannel],
    filter_channel: &str,
) -> Vec<AdminMessageRow> {
    messages
        .iter()
        .rev()
        .filter(|m| filter_channel.is_empty() || m.channel_id == filter_channel)
        .map(|m| {
            let channel_label = match channels.iter().find(|c| c.id == m.channel_id) {
                Some(c) if c.archived => format!("#{} (archived)", c.name),
                Some(c) => format!("#{}", c.name),
                None => format!("#{}", m.channel_id),
            };
            AdminMessageRow {
                id: m.id.to_string().into(),
                author: m.name.clone().into(),
                channel_label: channel_label.into(),
                body: m.body.clone().into(),
                time: format_expiry_timestamp(m.created_at).into(),
            }
        })
        .collect()
}

pub(crate) fn available_invite_count(invites: &[AdminInvite], now_secs: u64) -> usize {
    invites
        .iter()
        .filter(|inv| invite_status(inv, now_secs) == InviteStatus::Available)
        .count()
}

pub(crate) fn current_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        method: String,
        path: String,
        authorization: Option<String>,
        body: serde_json::Value,
    }

    fn spawn_mock_server<F>(handler: F) -> (String, Arc<Mutex<Vec<RecordedRequest>>>)
    where
        F: Fn(&RecordedRequest) -> (u16, serde_json::Value) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let rec_clone = recorded.clone();
        let handler = Arc::new(handler);

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut header_end = None;
                let mut content_length = 0usize;

                while let Ok(n) = stream.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&buf[..pos]);
                            for line in headers.lines().skip(1) {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.eq_ignore_ascii_case("content-length") {
                                        content_length = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if buf.len() >= end + content_length {
                            break;
                        }
                    }
                }

                let Some(end) = header_end else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buf[..end - 4]);
                let mut lines = head.lines();
                let request_line = lines.next().unwrap_or_default();
                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_owned();
                let path = parts.next().unwrap_or_default().to_owned();
                let mut authorization = None;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("authorization") {
                            authorization = Some(v.trim().to_owned());
                        }
                    }
                }
                let body_bytes = &buf[end..end + content_length];
                let body = if body_bytes.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::from_slice(body_bytes).unwrap_or(serde_json::Value::Null)
                };

                let req = RecordedRequest {
                    method,
                    path,
                    authorization,
                    body,
                };
                rec_clone.lock().unwrap().push(req.clone());
                let (status, response_json) = handler(&req);
                let payload = serde_json::to_vec(&response_json).unwrap();
                let reason = match status {
                    200 => "OK",
                    400 => "Bad Request",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    404 => "Not Found",
                    _ => "Error",
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(&payload);
                let _ = stream.flush();
            }
        });

        (format!("http://{addr}"), recorded)
    }

    fn test_client() -> reqwest::blocking::Client {
        reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap()
    }

    fn admin_member() -> Member {
        Member {
            id: "parent".into(),
            name: "Parent".into(),
            role: "admin".into(),
        }
    }

    fn regular_member() -> Member {
        Member {
            id: "m_kid".into(),
            name: "Kid".into(),
            role: "member".into(),
        }
    }

    #[test]
    fn parent_sign_in_validates_role_and_handles_401() {
        let client = test_client();
        let (server, recorded) = spawn_mock_server(|req| match req.authorization.as_deref() {
            Some("Bearer admin-secret-token") => (
                200,
                json!({
                    "self": {"id": "parent", "name": "Parent", "role": "admin"},
                    "channels": [{"id": "general", "name": "General", "kind": "text"}],
                    "members": [{"id": "parent", "name": "Parent", "role": "admin"}],
                    "messages": []
                }),
            ),
            Some("Bearer member-token") => (
                200,
                json!({
                    "self": {"id": "m1", "name": "Alex", "role": "member"},
                    "channels": [],
                    "members": [],
                    "messages": []
                }),
            ),
            _ => (401, json!({"error": "Invalid or revoked token"})),
        });

        let (session, state) = sign_in_parent_session(
            &client,
            Session {
                server: server.clone(),
                token: "admin-secret-token".into(),
            },
        )
        .expect("admin sign-in succeeds");
        assert_eq!(session.token, "admin-secret-token");
        assert!(is_admin(&state.me));

        let err = sign_in_parent_session(
            &client,
            Session {
                server: server.clone(),
                token: "member-token".into(),
            },
        )
        .err()
        .expect("member token must be rejected in parent sign-in");
        assert!(err.is_forbidden());

        let err = sign_in_parent_session(
            &client,
            Session {
                server,
                token: "wrong-token".into(),
            },
        )
        .err()
        .expect("invalid token must return 401");
        assert!(err.is_unauthorized());
        assert_eq!(recorded.lock().unwrap().len(), 3);
    }

    #[test]
    fn parent_sign_in_requires_https_and_nonempty_token() {
        let client = test_client();
        assert!(sign_in_parent(&client, "http://walkie.example.com", "secret-token").is_err());
        assert!(sign_in_parent(&client, "https://walkie.example.com", "   ").is_err());
        assert!(sign_in_parent(&client, "https://walkie.example.com", &"a".repeat(513)).is_err());
    }

    #[test]
    fn role_gating_blocks_non_admin_without_network_calls() {
        let client = test_client();
        let (server, recorded) = spawn_mock_server(|_| (200, json!({"ok": true})));
        let session = Session {
            server,
            token: "member-token".into(),
        };
        let member = regular_member();

        assert!(fetch_admin_state(&client, &session, &member)
            .err()
            .expect("forbidden")
            .is_forbidden());
        assert!(create_channel(&client, &session, &member, "Games", "text")
            .err()
            .expect("forbidden")
            .is_forbidden());
        assert!(
            update_channel(&client, &session, &member, "c1", Some("New"), Some(1), None)
                .err()
                .expect("forbidden")
                .is_forbidden()
        );
        assert!(create_invite(&client, &session, &member)
            .err()
            .expect("forbidden")
            .is_forbidden());
        assert!(revoke_invite(&client, &session, &member, 1)
            .err()
            .expect("forbidden")
            .is_forbidden());
        assert!(revoke_member(&client, &session, &member, "m2")
            .err()
            .expect("forbidden")
            .is_forbidden());
        assert!(delete_message(&client, &session, &member, 9)
            .err()
            .expect("forbidden")
            .is_forbidden());
        assert!(
            recorded.lock().unwrap().is_empty(),
            "non-admin must never issue admin HTTP requests"
        );
    }

    #[test]
    fn admin_api_requests_match_server_contract() {
        let client = test_client();
        let (server, recorded) = spawn_mock_server(|req| {
            match (req.method.as_str(), req.path.as_str()) {
                ("GET", "/api/admin/state") => (
                    200,
                    json!({
                        "channels": [
                            {"id": "general", "name": "General", "kind": "text", "position": 0, "archived": 0},
                            {"id": "old", "name": "Old Room", "kind": "voice", "position": 2, "archived": 1}
                        ],
                        "members": [
                            {"id": "parent", "name": "Parent", "role": "admin", "revoked": 0},
                            {"id": "m1", "name": "Sam", "role": "member", "revoked": 0},
                            {"id": "m2", "name": "Former", "role": "member", "revoked": 1}
                        ],
                        "invites": [
                            {"id": 7, "used": 0, "revoked": 0, "expires_at": 1_900_000_000, "created_at": 1_899_827_200}
                        ],
                        "messages": [
                            {"id": 42, "channel_id": "general", "member_id": "m1", "name": "Sam", "body": "Hi!", "created_at": 1_700_000_000}
                        ],
                        "voice_configured": true
                    }),
                ),
                ("POST", "/api/admin/channels/create") => (
                    200,
                    json!({"id": "c_new", "name": "Homework", "kind": "text", "position": 3, "archived": 0}),
                ),
                ("POST", "/api/admin/channels/update") => (200, json!({"ok": true})),
                ("POST", "/api/admin/invites") => (
                    200,
                    json!({"invite": "forest-lantern-river-pebble", "expires_at": 1_900_000_000}),
                ),
                ("POST", "/api/admin/revoke-invite") => (200, json!({"ok": true})),
                ("POST", "/api/admin/revoke") => (200, json!({"ok": true})),
                ("POST", "/api/admin/delete-message") => (200, json!({"ok": true})),
                _ => (404, json!({"error": "Not found"})),
            }
        });
        let session = Session {
            server,
            token: "admin-token-xyz".into(),
        };
        let admin = admin_member();

        let state = fetch_admin_state(&client, &session, &admin).unwrap();
        assert_eq!(state.channels.len(), 2);
        assert!(!state.channels[0].archived);
        assert!(state.channels[1].archived);
        assert_eq!(state.members.len(), 3);
        assert!(state.members[2].revoked);
        assert_eq!(state.invites[0].id, 7);
        assert_eq!(state.messages[0].id, 42);

        let created = create_channel(&client, &session, &admin, "  Homework  ", "text").unwrap();
        assert_eq!(created.id, "c_new");
        assert_eq!(created.name, "Homework");

        update_channel(
            &client,
            &session,
            &admin,
            "general",
            Some("Family Chat"),
            Some(5),
            None,
        )
        .unwrap();
        update_channel(&client, &session, &admin, "general", None, None, Some(true)).unwrap();

        let invite = create_invite(&client, &session, &admin).unwrap();
        assert_eq!(invite.invite, "forest-lantern-river-pebble");
        assert_eq!(invite.expires_at, 1_900_000_000);

        revoke_invite(&client, &session, &admin, 7).unwrap();
        revoke_member(&client, &session, &admin, "m1").unwrap();
        delete_message(&client, &session, &admin, 42).unwrap();

        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 8);
        for req in reqs.iter() {
            assert_eq!(req.authorization.as_deref(), Some("Bearer admin-token-xyz"));
        }
        assert_eq!(reqs[1].body, json!({"name": "Homework", "kind": "text"}));
        assert_eq!(
            reqs[2].body,
            json!({"id": "general", "name": "Family Chat", "position": 5})
        );
        assert_eq!(reqs[3].body, json!({"id": "general", "archived": true}));
        assert_eq!(reqs[4].body, json!({}));
        assert_eq!(reqs[5].body, json!({"id": 7}));
        assert_eq!(reqs[6].body, json!({"member_id": "m1"}));
        assert_eq!(reqs[7].body, json!({"message_id": 42}));
    }

    #[test]
    fn admin_api_surfaces_401_and_403_errors() {
        let client = test_client();
        let (server, _) = spawn_mock_server(|req| match req.path.as_str() {
            "/api/admin/state" => (401, json!({"error": "Invalid or revoked token"})),
            "/api/admin/invites" => (403, json!({"error": "Parent access required"})),
            _ => (400, json!({"error": "Bad request"})),
        });
        let session = Session {
            server,
            token: "expired-token".into(),
        };
        let admin = admin_member();

        let err_401 = fetch_admin_state(&client, &session, &admin)
            .err()
            .expect("401");
        assert!(err_401.is_unauthorized());
        assert_eq!(err_401.message, "Invalid or revoked token");

        let err_403 = create_invite(&client, &session, &admin).err().expect("403");
        assert!(err_403.is_forbidden());
        assert_eq!(err_403.message, "Parent access required");
    }

    #[test]
    fn validates_parent_revocation_and_channel_inputs() {
        let client = test_client();
        let (server, recorded) = spawn_mock_server(|_| (200, json!({"ok": true})));
        let session = Session {
            server,
            token: "admin-token".into(),
        };
        let admin = admin_member();

        assert!(revoke_member(&client, &session, &admin, "parent").is_err());
        assert!(create_channel(&client, &session, &admin, "   ", "text").is_err());
        assert!(create_channel(&client, &session, &admin, &"x".repeat(33), "text").is_err());
        assert!(create_channel(&client, &session, &admin, "Room", "video").is_err());
        assert!(parse_channel_position("-1").is_err());
        assert!(parse_channel_position("10001").is_err());
        assert!(parse_channel_position("abc").is_err());
        assert_eq!(parse_channel_position("42").unwrap(), 42);
        assert_eq!(step_channel_position("0", -1), "0");
        assert_eq!(step_channel_position("2", 1), "3");
        assert_eq!(step_channel_position("10000", 5), "10000");
        assert!(recorded.lock().unwrap().is_empty());
    }

    #[test]
    fn builds_sorted_channel_member_invite_and_message_views() {
        let channels = vec![
            AdminChannel {
                id: "z_voice".into(),
                name: "Voice".into(),
                kind: "voice".into(),
                position: 2,
                archived: false,
            },
            AdminChannel {
                id: "a_general".into(),
                name: "General".into(),
                kind: "text".into(),
                position: 0,
                archived: false,
            },
            AdminChannel {
                id: "b_old".into(),
                name: "Archive 2".into(),
                kind: "text".into(),
                position: 5,
                archived: true,
            },
            AdminChannel {
                id: "a_old".into(),
                name: "Archive 1".into(),
                kind: "voice".into(),
                position: 1,
                archived: true,
            },
        ];
        let (active, archived) = build_admin_channel_rows(&channels);
        assert_eq!(active.len(), 2);
        assert_eq!(active[0].id.as_str(), "a_general");
        assert_eq!(active[1].id.as_str(), "z_voice");
        assert_eq!(archived.len(), 2);
        assert_eq!(archived[0].id.as_str(), "a_old");
        assert_eq!(archived[1].id.as_str(), "b_old");

        let filters = build_admin_channel_filters(&channels);
        assert_eq!(filters[0].id.as_str(), "");
        assert_eq!(filters[0].label.as_str(), "All channels");
        assert_eq!(filters[1].label.as_str(), "#General");
        assert_eq!(filters[2].label.as_str(), "Voice");
        assert_eq!(filters[3].label.as_str(), "Archive 1 (archived)");

        let members = vec![
            AdminMember {
                id: "parent".into(),
                name: "Parent".into(),
                role: "admin".into(),
                revoked: false,
            },
            AdminMember {
                id: "m1".into(),
                name: "Alex".into(),
                role: "member".into(),
                revoked: false,
            },
            AdminMember {
                id: "m2".into(),
                name: "Guest".into(),
                role: "member".into(),
                revoked: true,
            },
        ];
        let (approved, revoked) = build_admin_member_rows(&members);
        assert_eq!(approved.len(), 2);
        assert!(!approved[0].can_revoke);
        assert_eq!(approved[0].role_label.as_str(), "Server owner");
        assert!(approved[1].can_revoke);
        assert_eq!(revoked.len(), 1);
        assert!(!revoked[0].can_revoke);
        assert_eq!(revoked[0].role_label.as_str(), "Access removed");

        let now = 1_800_000_000;
        let invites = vec![
            AdminInvite {
                id: 1,
                used: false,
                revoked: false,
                expires_at: Some(now + 3600),
                created_at: Some(now - 60),
            },
            AdminInvite {
                id: 2,
                used: true,
                revoked: false,
                expires_at: Some(now + 3600),
                created_at: Some(now - 120),
            },
            AdminInvite {
                id: 3,
                used: false,
                revoked: true,
                expires_at: Some(now + 3600),
                created_at: Some(now - 180),
            },
            AdminInvite {
                id: 4,
                used: false,
                revoked: false,
                expires_at: Some(now - 10),
                created_at: Some(now - 3600),
            },
            AdminInvite {
                id: 5,
                used: false,
                revoked: false,
                expires_at: None,
                created_at: None,
            },
        ];
        let invite_rows = build_admin_invite_rows(&invites, now);
        assert_eq!(invite_rows[0].status_code.as_str(), "available");
        assert!(invite_rows[0].can_revoke);
        assert_eq!(invite_rows[1].status_code.as_str(), "used");
        assert!(!invite_rows[1].can_revoke);
        assert_eq!(invite_rows[2].status_code.as_str(), "revoked");
        assert!(!invite_rows[2].can_revoke);
        assert_eq!(invite_rows[3].status_code.as_str(), "expired");
        assert!(!invite_rows[3].can_revoke);
        assert_eq!(invite_rows[4].status_code.as_str(), "available");
        assert_eq!(invite_rows[4].detail.as_str(), "Legacy code · no expiry");
        assert_eq!(available_invite_count(&invites, now), 2);

        let messages = vec![
            Message {
                id: 10,
                channel_id: "a_general".into(),
                member_id: "m1".into(),
                name: "Alex".into(),
                body: "First".into(),
                created_at: 1_700_000_000,
            },
            Message {
                id: 11,
                channel_id: "b_old".into(),
                member_id: "parent".into(),
                name: "Parent".into(),
                body: "Archived note".into(),
                created_at: 1_700_000_100,
            },
        ];
        let all_rows = build_admin_message_rows(&messages, &channels, "");
        assert_eq!(all_rows.len(), 2);
        assert_eq!(all_rows[0].id.as_str(), "11");
        assert_eq!(all_rows[0].channel_label.as_str(), "#Archive 2 (archived)");
        assert_eq!(all_rows[1].id.as_str(), "10");
        assert_eq!(all_rows[1].channel_label.as_str(), "#General");

        let filtered = build_admin_message_rows(&messages, &channels, "a_general");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id.as_str(), "10");
    }
}
