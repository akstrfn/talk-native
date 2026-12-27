use super::*;

const ENDPOINT: &str = "ocs/v2.php/apps/notifications/api/v2/notifications";

pub struct Invitation {
    pub id: u64,
    pub token: String,
    pub timestamp: i64,
}

fn invitation(item: &Value, user: &str) -> Option<Invitation> {
    // Missed calls also have object_type=call. Only a live answer/join
    // action has this fragment. Never follow a notification-supplied URL.
    if item["app"] != "spreed"
        || item["object_type"] != "call"
        || user.is_empty()
        || item["user"] != user
        || item["shouldNotify"] == false
        || !item["actions"].as_array()?.iter().any(|a| {
            a["primary"] == true
                && a["link"]
                    .as_str()
                    .is_some_and(|s| s.ends_with("#direct-call"))
        })
    {
        return None;
    }
    let token = item["object_id"].as_str()?;
    parse::validate_conversation_token("call_invitation", token).ok()?;
    if token.contains(['/', '\\']) {
        return None;
    }
    Some(Invitation {
        id: item["notification_id"].as_u64().filter(|n| *n > 0)?,
        token: token.to_owned(),
        timestamp: chrono::DateTime::parse_from_rfc3339(item["datetime"].as_str()?)
            .ok()?
            .timestamp(),
    })
}

impl Client {
    pub async fn call_invitations(&self) -> Result<Vec<Invitation>, ApiError> {
        let op = "call_invitations";
        let auth = self.session_auth(op)?;
        let mut query = format_query();
        query.insert("app".into(), "spreed".into());
        query.insert("objectType".into(), "call".into());
        let raw = self
            .ocs_execute(op, &auth, Method::GET, ENDPOINT, query, None)
            .await?;
        require_success(op, &raw)?;
        if raw.status == 204
            || raw
                .headers
                .get("x-nextcloud-user-status")
                .is_some_and(|v| v == "dnd")
        {
            return Ok(vec![]);
        }
        let payload = parse::extract_ocs_payload(op, raw.status, &raw.body)?;
        let Some(Value::Array(rows)) = payload.data else {
            return Err(invalid());
        };
        Ok(rows
            .iter()
            .filter_map(|row| invitation(row, auth.credentials.user_id()))
            .collect())
    }

    pub async fn dismiss_call_invitation(&self, id: u64) -> Result<(), ApiError> {
        if id == 0 {
            return Err(invalid());
        }
        let op = "dismiss_call_invitation";
        let auth = self.session_auth(op)?;
        self.ocs_void(
            op,
            &auth,
            Method::DELETE,
            &format!("{ENDPOINT}/{id}"),
            None,
            true,
        )
        .await
    }
}
