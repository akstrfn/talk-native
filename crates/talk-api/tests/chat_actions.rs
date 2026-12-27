mod support;

use support as common;
#[path = "chat_actions/mutations.rs"]
mod mutations;
#[path = "chat_actions/reactions.rs"]
mod reactions;
#[path = "chat_actions/reads.rs"]
mod reads;
