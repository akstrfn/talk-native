pub use crate::support::{AUTH, authenticated, query_value, session_with_features};
use talk_api::{CreatePoll, UpdateDraftPoll, VotePoll};

pub fn create_request(question: &str, options: &[&str]) -> CreatePoll {
    let mut request = CreatePoll::default();
    request.question = question.to_owned();
    request.options = options.iter().map(|value| (*value).to_owned()).collect();
    request
}

pub fn update_draft_request(question: &str, options: &[&str]) -> UpdateDraftPoll {
    let mut request = UpdateDraftPoll::default();
    request.question = question.to_owned();
    request.options = options.iter().map(|value| (*value).to_owned()).collect();
    request
}

pub fn vote_request(option_ids: &[i32]) -> VotePoll {
    let mut request = VotePoll::default();
    request.option_ids = option_ids.to_vec();
    request
}
