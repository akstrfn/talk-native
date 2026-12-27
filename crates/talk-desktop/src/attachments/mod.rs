//! Local attachment boundary shared by picker/drop confirmation, background
//! workers and image previews.
//!
//! This module performs no GUI, network, portal or profile work. Path
//! validation is a pure check with no filesystem I/O; the Linux reader pins a
//! regular file without following symlinks; preview decoding is bounded to
//! PNG/JPEG and returns owned RGBA pixels.

mod path;
mod preview;
pub(crate) use preview::{decode_enlarged, thumbnail};
mod read;

pub use path::{AttachmentPath, ConfirmationTarget, FileConfirmation, PathError, TargetError};
pub use preview::{
    MAX_PREVIEW_BYTES, MAX_PREVIEW_DIMENSION, PreviewError, PreviewImage, decode_preview,
};
pub use read::{MAX_ATTACHMENT_BYTES, ReadError, read_attachment};

#[cfg(test)]
mod tests;

#[cfg(target_os = "android")]
pub(crate) use read::read_bounded;

pub(crate) fn valid_document_name(name: &str) -> bool {
    !name.trim().is_empty()
        && talk_api::valid_attachment_segment(name)
        && path::check_display_chars(name).is_ok()
}
