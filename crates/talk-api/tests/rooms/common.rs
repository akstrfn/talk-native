use std::future::Future;

pub use crate::support::{AUTH, authenticated, query_value, session_with_features};
use crate::support::{ReplyQueue, Response, TestServer, push_response};
use talk_api::{
    AddParticipant, ApiError, FetchParticipants, JoinConversation, UpdateAllAttendeePermissions,
    UpdateAttendeePermissions,
};

/// Pushes a successful OCS envelope, awaits one void call and checks its wire
/// shape. Keeps route tables in the tests compact and uniform.
pub async fn expect_void(
    server: &TestServer,
    queue: &ReplyQueue,
    future: impl Future<Output = Result<(), ApiError>>,
    method: &str,
    target: &str,
    body: &str,
) {
    let before = server.request_count();
    push_response(queue, Response::ocs("{}"));
    future.await.unwrap();
    assert_eq!(server.request_count(), before + 1);
    let request = server.requests().last().unwrap().clone();
    assert_eq!(request.method, method, "method for {target}");
    assert_eq!(request.target, target);
    assert_eq!(request.body_text(), body, "body for {target}");
    assert_eq!(request.header("authorization"), Some(AUTH));
}

pub fn fetch_participants(include_status: bool) -> FetchParticipants {
    let mut request = FetchParticipants::default();
    request.include_status = include_status;
    request
}

pub fn add_participant(participant: &str, source: &str) -> AddParticipant {
    let mut request = AddParticipant::default();
    request.participant = participant.to_owned();
    request.source = source.to_owned();
    request
}

pub fn join_conversation(password: &str, force: bool) -> JoinConversation {
    let mut request = JoinConversation::default();
    request.password = password.to_owned();
    request.force = force;
    request
}

pub fn attendee_permissions(
    attendee_id: &str,
    method: &str,
    permissions: i32,
) -> UpdateAttendeePermissions {
    let mut request = UpdateAttendeePermissions::default();
    request.attendee_id = attendee_id.to_owned();
    request.method = method.to_owned();
    request.permissions = permissions;
    request
}

pub fn all_attendee_permissions(method: &str, permissions: i32) -> UpdateAllAttendeePermissions {
    let mut request = UpdateAllAttendeePermissions::default();
    request.method = method.to_owned();
    request.permissions = permissions;
    request
}

/// Legacy/reference fixture: HTTP 409 carrying an OCS success envelope.
pub fn conflict_ocs(data: &str) -> Response {
    let mut response = Response::ocs(data);
    response.status = 409;
    response
}

/// Real Nextcloud fixture: OCS v2 renders a 409 DataResponse with
/// `meta.status = "failure"` and `meta.statuscode = 409`.
pub fn v2_conflict_ocs(data: &str) -> Response {
    Response::json(
        409,
        format!(
            r#"{{"ocs":{{"meta":{{"status":"failure","statuscode":409,"message":"Conflict"}},"data":{data}}}}}"#
        ),
    )
}
