//! Pure path and confirmation binding for a single local attachment.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

const MAX_PATH_LEN: usize = 4095;
const MAX_SEGMENT_LEN: usize = 255;
const MAX_TARGET_CHARS: usize = 1024;

/// Why a path or a dropped path list cannot be used as an attachment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathError {
    /// A drop/picker result must contain exactly one path.
    NotSingle,
    /// The native path is not valid Unicode.
    NotUnicode,
    /// A Unicode control character (including NUL) is present.
    Control,
    /// A bidirectional formatting control is present.
    Bidi,
    /// A network/UNC/device-namespace path is present.
    Network,
    /// A backslash is present in a POSIX path.
    Backslash,
    /// The path is not absolute.
    NotAbsolute,
    /// A repeated or trailing separator produces an empty component.
    EmptySegment,
    /// A `.` or `..` component is present.
    DotSegment,
    /// The complete path exceeds the length limit.
    TooLong,
    /// A single component exceeds the length limit.
    ComponentTooLong,
    /// The path names a root rather than a single file.
    NotFile,
    /// A platform-specific ambiguous spelling is present.
    Ambiguous,
}

impl fmt::Display for PathError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NotSingle => "choose exactly one file",
            Self::NotUnicode => "path is not valid Unicode",
            Self::Control => "path contains a control character",
            Self::Bidi => "path contains a bidirectional control",
            Self::Network => "network paths are not supported",
            Self::Backslash => "path contains a backslash",
            Self::NotAbsolute => "path is not absolute",
            Self::EmptySegment => "path contains an empty component",
            Self::DotSegment => "path contains a dot component",
            Self::TooLong => "path is too long",
            Self::ComponentTooLong => "file name is too long",
            Self::NotFile => "path does not name a file",
            Self::Ambiguous => "path is ambiguous on this platform",
        })
    }
}

impl std::error::Error for PathError {}

/// A path already validated for display in the upload confirmation.
///
/// Construction never touches the filesystem: confirmation covers this path,
/// account, room and title, not the file bytes. The file is pinned and
/// inspected only when [`super::read_attachment`] is later called. The original
/// native spelling is preserved, including Unicode file names.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AttachmentPath(PathBuf);

impl AttachmentPath {
    /// Validate a single absolute local path for confirmation.
    pub fn new(path: impl AsRef<Path>) -> Result<Self, PathError> {
        let path = path.as_ref();
        validate(path)?;
        let name = path
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or(PathError::NotFile)?;
        if !super::valid_document_name(name) {
            return Err(PathError::Ambiguous);
        }
        Ok(Self(path.to_path_buf()))
    }

    /// Validate that a drop or picker result contains exactly one path.
    pub fn from_paths(paths: &[PathBuf]) -> Result<Self, PathError> {
        match paths {
            [only] => Self::new(only),
            _ => Err(PathError::NotSingle),
        }
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// The validated final component, as a native file name.
    pub fn file_name(&self) -> &OsStr {
        self.0
            .file_name()
            .expect("validated attachment paths always name a file")
    }

    pub fn display(&self) -> std::path::Display<'_> {
        self.0.display()
    }

    pub fn to_path_buf(&self) -> PathBuf {
        self.0.clone()
    }
}

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

pub(super) fn check_display_chars(text: &str) -> Result<(), PathError> {
    if text.chars().any(char::is_control) {
        return Err(PathError::Control);
    }
    if text.chars().any(is_bidi_control) {
        return Err(PathError::Bidi);
    }
    Ok(())
}

#[cfg(not(windows))]
fn validate(path: &Path) -> Result<(), PathError> {
    let text = path.to_str().ok_or(PathError::NotUnicode)?;
    if text.len() > MAX_PATH_LEN {
        return Err(PathError::TooLong);
    }
    check_display_chars(text)?;
    if text.contains('\\') {
        return Err(PathError::Backslash);
    }
    if !text.starts_with('/') || !path.is_absolute() {
        return Err(PathError::NotAbsolute);
    }
    if text.starts_with("//") {
        return Err(PathError::Network);
    }
    if text == "/" {
        return Err(PathError::NotFile);
    }
    if text.ends_with('/') {
        return Err(PathError::EmptySegment);
    }
    for segment in text[1..].split('/') {
        if segment.is_empty() {
            return Err(PathError::EmptySegment);
        }
        if segment == "." || segment == ".." {
            return Err(PathError::DotSegment);
        }
        if segment.len() > MAX_SEGMENT_LEN {
            return Err(PathError::ComponentTooLong);
        }
    }
    if path.file_name().is_none() {
        return Err(PathError::NotFile);
    }
    Ok(())
}

#[cfg(windows)]
fn validate(path: &Path) -> Result<(), PathError> {
    use std::path::{Component, Prefix};

    let text = path.to_str().ok_or(PathError::NotUnicode)?;
    if text.encode_utf16().count() > MAX_PATH_LEN {
        return Err(PathError::TooLong);
    }
    check_display_chars(text)?;
    if text.starts_with("\\\\") || text.starts_with("//") {
        return Err(PathError::Network);
    }

    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(PathError::NotAbsolute);
    };
    if !matches!(prefix.kind(), Prefix::Disk(_)) {
        return Err(PathError::Network);
    }
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err(PathError::NotAbsolute);
    }

    // A disk prefix is exactly one ASCII drive letter and ':'.
    if !text.is_char_boundary(2) || text.len() < 3 {
        return Err(PathError::NotAbsolute);
    }
    let mut tail = text[2..].chars();
    let Some(separator) = tail.next() else {
        return Err(PathError::NotAbsolute);
    };
    if separator != '\\' && separator != '/' {
        return Err(PathError::NotAbsolute);
    }
    let body = tail.as_str();
    if body.is_empty() {
        return Err(PathError::NotFile);
    }
    if body.ends_with('\\') || body.ends_with('/') {
        return Err(PathError::EmptySegment);
    }
    for segment in body.split(['\\', '/']) {
        if segment.is_empty() {
            return Err(PathError::EmptySegment);
        }
        if segment == "." || segment == ".." {
            return Err(PathError::DotSegment);
        }
        if segment.encode_utf16().count() > MAX_SEGMENT_LEN {
            return Err(PathError::ComponentTooLong);
        }
        if segment.contains(':')
            || segment
                .chars()
                .any(|ch| matches!(ch, '<' | '>' | '"' | '|' | '?' | '*'))
        {
            return Err(PathError::Ambiguous);
        }
        // DOS devices remain reserved even with a file extension. Win32
        // also interprets the superscript forms as serial/printer numbers.
        let stem = segment
            .split('.')
            .next()
            .unwrap()
            .trim_end_matches(' ')
            .to_ascii_uppercase();
        let port = stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"));
        if matches!(
            stem.as_str(),
            "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$"
        ) || port.is_some_and(|p| {
            matches!(
                p,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        }) || segment.ends_with('.')
            || segment.ends_with(' ')
        {
            return Err(PathError::Ambiguous);
        }
    }
    if path.file_name().is_none() {
        return Err(PathError::NotFile);
    }
    Ok(())
}

/// Why an account/room binding for a confirmation is invalid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetError {
    EmptyAccount,
    EmptyRoom,
    EmptyTitle,
    Control,
    Bidi,
    TooLong,
}

impl fmt::Display for TargetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::EmptyAccount => "account is empty",
            Self::EmptyRoom => "conversation is empty",
            Self::EmptyTitle => "conversation title is empty",
            Self::Control => "conversation target contains a control character",
            Self::Bidi => "conversation target contains a bidirectional control",
            Self::TooLong => "conversation target is too long",
        })
    }
}

impl std::error::Error for TargetError {}

/// Stable identity and title shown in an upload confirmation.
///
/// Equality is exact so a changed account, room or title invalidates a pending
/// confirmation.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ConfirmationTarget {
    account_id: String,
    room_token: String,
    room_title: String,
}

impl ConfirmationTarget {
    pub fn new(
        account_id: impl Into<String>,
        room_token: impl Into<String>,
        room_title: impl Into<String>,
    ) -> Result<Self, TargetError> {
        let account_id = account_id.into();
        validate_target_field(&account_id, TargetError::EmptyAccount)?;
        let room_token = room_token.into();
        validate_target_field(&room_token, TargetError::EmptyRoom)?;
        let room_title = room_title.into();
        validate_target_field(&room_title, TargetError::EmptyTitle)?;
        Ok(Self {
            account_id,
            room_token,
            room_title,
        })
    }

    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    pub fn room_token(&self) -> &str {
        &self.room_token
    }

    pub fn room_title(&self) -> &str {
        &self.room_title
    }
}

fn validate_target_field(value: &str, empty: TargetError) -> Result<(), TargetError> {
    if value.is_empty() {
        return Err(empty);
    }
    if value.chars().count() > MAX_TARGET_CHARS {
        return Err(TargetError::TooLong);
    }
    if value.chars().any(char::is_control) {
        return Err(TargetError::Control);
    }
    if value.chars().any(is_bidi_control) {
        return Err(TargetError::Bidi);
    }
    Ok(())
}

/// A user-confirmed file upload bound to an account, room and room title.
///
/// This confirms the validated path and target only; no file content or
/// metadata is inspected until the confirmed path is read after confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileConfirmation<P = AttachmentPath> {
    target: ConfirmationTarget,
    path: P,
}

impl<P> FileConfirmation<P> {
    pub fn new(target: ConfirmationTarget, path: P) -> Self {
        Self { target, path }
    }

    pub fn target(&self) -> &ConfirmationTarget {
        &self.target
    }

    pub fn path(&self) -> &P {
        &self.path
    }

    pub fn account_id(&self) -> &str {
        self.target.account_id()
    }

    pub fn room_token(&self) -> &str {
        self.target.room_token()
    }

    pub fn room_title(&self) -> &str {
        self.target.room_title()
    }

    /// True only while the same account, room and title are still current.
    pub fn is_current_for(&self, target: &ConfirmationTarget) -> bool {
        self.target == *target
    }
}
