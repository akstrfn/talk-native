//! Legacy-compatible QSettings INI codec and raw-line patcher.
//!
//! The codec intentionally keeps file bytes and untouched lines verbatim. It
//! interprets only the `[app]`, `[General] activeAccountId` and
//! `[accounts] list` keys, leaving unknown keys, comments, ordering and account
//! JSON extensions intact.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Map, Value};

use super::model::{DesktopProfile, SavedAccount, SettingsError};

pub(crate) const MAX_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_LINES: usize = 65536;
const BOM: &[u8] = b"\xef\xbb\xbf";
pub(super) const CREDENTIAL_GROUP: &[u8] = b"credentials";
pub(super) const FALLBACK_GROUP: &[u8] = b"credentialStoreFallback";

#[derive(Clone, Copy)]
pub(crate) struct Line<'a> {
    pub raw: &'a [u8],
    pub start: usize,
    pub group: &'a [u8],
    pub key: &'a [u8],
    pub value: &'a [u8],
}

fn trim(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if matches!(first, b' ' | b'\t' | b'\r' | b'\n') {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if matches!(last, b' ' | b'\t' | b'\r' | b'\n') {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

pub(crate) fn parse_lines(data: &[u8]) -> Result<Vec<Line<'_>>, SettingsError> {
    let mut file = data;
    let mut base = 0usize;
    if file.starts_with(BOM) {
        file = &file[BOM.len()..];
        base += BOM.len();
    }
    let mut result = Vec::new();
    let mut group: &[u8] = b"General";
    let mut cursor = base;
    while !file.is_empty() {
        let end = file.iter().position(|&b| b == b'\n');
        let raw_len = match end {
            Some(index) => index + 1,
            None => file.len(),
        };
        let raw = &file[..raw_len];
        let line = trim(raw);
        let mut key: &[u8] = b"";
        let mut value: &[u8] = b"";
        if line.starts_with(b"[") {
            let close = line
                .iter()
                .position(|&b| b == b']')
                .ok_or(SettingsError::Invalid)?;
            group = trim(&line[1..close]);
            let tail = trim(&line[close + 1..]);
            if group.is_empty() || (!tail.is_empty() && !tail.starts_with(b";")) {
                return Err(SettingsError::Invalid);
            }
        } else if !line.starts_with(b";")
            && let Some(eq) = line.iter().position(|&b| b == b'=')
        {
            key = trim(&line[..eq]);
            value = trim(&line[eq + 1..]);
        }
        result.push(Line {
            raw,
            start: cursor,
            group,
            key,
            value,
        });
        file = &file[raw_len..];
        cursor += raw_len;
    }
    Ok(result)
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn is_valid_codepoint(code: u32) -> bool {
    code <= 0x10ffff && !(0xd800..=0xdfff).contains(&code)
}

pub(crate) fn decode(input: &[u8]) -> Result<String, SettingsError> {
    let quoted = input.first() == Some(&b'"');
    let after_quote = if quoted { &input[1..] } else { input };
    let bytes = after_quote.starts_with(b"@ByteArray(");
    let mut rest = after_quote;
    let mut value = Vec::new();
    let mut closed = !quoted;
    while let Some((&ch, tail)) = rest.split_first() {
        rest = tail;
        if quoted && ch == b'"' {
            let tail_trimmed = trim(rest);
            closed = tail_trimmed.is_empty() || tail_trimmed.starts_with(b";");
            break;
        }
        if !quoted && ch == b';' {
            value.truncate(trim(&value).len());
            break;
        }
        if ch != b'\\' {
            value.push(ch);
            continue;
        }
        let Some((&escaped, tail)) = rest.split_first() else {
            return Err(SettingsError::Invalid);
        };
        rest = tail;
        if escaped == b'x' {
            let mut code: u32 = 0;
            let mut digits = 0usize;
            for &byte in rest {
                let Some(digit) = hex_digit(byte) else {
                    break;
                };
                code = code
                    .checked_mul(16)
                    .and_then(|v| v.checked_add(u32::from(digit)))
                    .ok_or(SettingsError::Invalid)?;
                digits += 1;
            }
            if digits == 0 {
                return Err(SettingsError::Invalid);
            }
            rest = &rest[digits..];
            let limit = if bytes { 0xff } else { 0xffff };
            if code > limit || !is_valid_codepoint(code) {
                return Err(SettingsError::Invalid);
            }
            if bytes {
                value.push(code as u8);
            } else {
                let Some(character) = char::from_u32(code) else {
                    return Err(SettingsError::Invalid);
                };
                let mut buffer = [0u8; 4];
                value.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
            }
            continue;
        }
        let replacement = match escaped {
            b'a' => 0x07,
            b'b' => 0x08,
            b'f' => 0x0c,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 0x0b,
            b'\\' => b'\\',
            b'"' => b'"',
            b'\'' => b'\'',
            _ => return Err(SettingsError::Invalid),
        };
        value.push(replacement);
    }
    if !closed || value.contains(&0) {
        return Err(SettingsError::Invalid);
    }
    let decoded = String::from_utf8(value).map_err(|_| SettingsError::Invalid)?;
    if decoded.starts_with("@ByteArray(") && decoded.ends_with(')') {
        return Ok(decoded[11..decoded.len() - 1].to_string());
    }
    if decoded == "@Invalid()" {
        return Ok(String::new());
    }
    if decoded.starts_with("@@") {
        return Ok(decoded[1..].to_string());
    }
    Ok(decoded)
}

pub(crate) fn legacy_string(raw: &[u8]) -> Result<String, SettingsError> {
    let value = if raw.starts_with(b"\"") {
        &raw[1..]
    } else {
        raw
    };
    if (value.starts_with(b"@") && !value.starts_with(b"@@"))
        || (!raw.starts_with(b"\"") && raw.contains(&b','))
    {
        return Err(SettingsError::Invalid);
    }
    decode(raw)
}

pub(crate) fn valid_legacy_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

pub(crate) fn quote(value: &str, bytes: bool) -> String {
    let mut out = Vec::with_capacity(value.len() + 8);
    if bytes {
        out.extend_from_slice(b"\"@ByteArray(");
    } else {
        out.push(b'"');
        if value.starts_with('@') {
            out.push(b'@');
        }
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut after_hex = false;
    for &byte in value.as_bytes() {
        if byte < 32 || (bytes && byte >= 127) || (after_hex && byte.is_ascii_hexdigit()) {
            out.push(b'\\');
            out.push(b'x');
            out.push(HEX[usize::from(byte >> 4)]);
            out.push(HEX[usize::from(byte & 15)]);
            after_hex = true;
            continue;
        }
        after_hex = false;
        if byte == b'\\' || byte == b'"' {
            out.push(b'\\');
        }
        out.push(byte);
    }
    if bytes {
        out.extend_from_slice(b")\"");
    } else {
        out.push(b'"');
    }
    // For text values the source is valid UTF-8 and only ASCII escapes are
    // added. For byte arrays every non-ASCII byte is hex escaped above.
    String::from_utf8(out).expect("QSettings quoting preserves UTF-8")
}

// Read and patch the same list. Unknown QSettings keys stay untouched.
macro_rules! app_keys {
    ($visit:ident) => {
        $visit!("themeMode", theme_mode);
        $visit!("logLevel", log_level);
        $visit!("zoomPercent", zoom_percent);
        $visit!("highContrast", high_contrast);
        $visit!("largeText", large_text);
        $visit!("launchInBackground", launch_in_background);
        $visit!("monochromeTray", monochrome_tray);
        $visit!("notificationPreviews", notification_previews);
        $visit!("inlineImages", inline_images);
        $visit!("sendOnEnter", send_on_enter);
        $visit!("runOnStartup", run_on_startup);
        $visit!("closeToTray", close_to_tray);
        $visit!("playMessageSound", play_message_sound);
        $visit!("playCallSound", play_call_sound);
        $visit!("showNotifications", show_notifications);
        $visit!("lastActiveAccountId", last_active_account_id);
    };
}

trait AppValue: ToString + Sized {
    fn parse(value: String) -> Result<Self, SettingsError>;
    fn encode(&self) -> String {
        self.to_string()
    }
}

impl AppValue for String {
    fn parse(value: String) -> Result<Self, SettingsError> {
        Ok(value)
    }

    fn encode(&self) -> String {
        quote(self, false)
    }
}

impl AppValue for i32 {
    fn parse(value: String) -> Result<Self, SettingsError> {
        if value.starts_with('+') {
            return Err(SettingsError::Invalid);
        }
        value.parse().map_err(|_| SettingsError::Invalid)
    }
}

impl AppValue for bool {
    fn parse(value: String) -> Result<Self, SettingsError> {
        Ok(!value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false"))
    }
}

fn read_accounts(
    data: &str,
    accounts: &mut Vec<SavedAccount>,
    mut originals: Option<&mut BTreeMap<String, Map<String, Value>>>,
) -> Result<(), SettingsError> {
    if data.is_empty() {
        return Ok(());
    }
    let root: Value = serde_json::from_str(data).map_err(|_| SettingsError::Invalid)?;
    let array = root.as_array().ok_or(SettingsError::Invalid)?;
    let mut ids = HashSet::new();
    for entry in array {
        let object = entry.as_object().ok_or(SettingsError::Invalid)?;
        let mut account = SavedAccount::default();
        for (key, field) in [
            ("id", &mut account.id),
            ("serverUrl", &mut account.server_url),
            ("loginName", &mut account.login_name),
            ("displayName", &mut account.display_name),
            ("userId", &mut account.user_id),
        ] {
            if let Some(value) = object.get(key) {
                *field = value.as_str().ok_or(SettingsError::Invalid)?.to_string();
            }
        }
        if !super::valid_credential_id(&account.id) || !ids.insert(account.id.clone()) {
            return Err(SettingsError::Invalid);
        }
        if let Some(capabilities) = object.get("talkCapabilities") {
            let capabilities = capabilities.as_object().ok_or(SettingsError::Invalid)?;
            account.talk_capabilities = capabilities.clone();
        }
        if let Some(originals) = originals.as_deref_mut() {
            originals.insert(account.id.clone(), object.clone());
        }
        accounts.push(account);
    }
    Ok(())
}

pub(crate) fn profile(
    input: &[Line<'_>],
    originals: Option<&mut BTreeMap<String, Map<String, Value>>>,
) -> Result<DesktopProfile, SettingsError> {
    let mut values: BTreeMap<(&[u8], &[u8]), &[u8]> = BTreeMap::new();
    for line in input {
        if !line.key.is_empty()
            && (line.group == b"app" || line.group == b"General" || line.group == b"accounts")
        {
            values.insert((line.group, line.key), line.value);
        }
    }
    let get =
        |group: &[u8], key: &[u8]| values.get(&(group, key)).map(|raw| decode(raw)).transpose();
    let mut result = DesktopProfile::default();
    macro_rules! read_app {
        ($key:literal, $field:ident) => {
            if let Some(value) = get(b"app", $key.as_bytes())? {
                result.app.$field = AppValue::parse(value)?;
            }
        };
    }
    app_keys!(read_app);
    result.root_active_account_id = get(b"General", b"activeAccountId")?.unwrap_or_default();
    if let Some(data) = get(b"accounts", b"list")? {
        read_accounts(&data, &mut result.accounts, originals)?;
    }
    Ok(result)
}

pub(crate) fn changes(
    before: &DesktopProfile,
    after: &DesktopProfile,
    originals: &mut BTreeMap<String, Map<String, Value>>,
) -> BTreeMap<(&'static str, &'static str), String> {
    let mut pending: BTreeMap<(&'static str, &'static str), String> = BTreeMap::new();
    macro_rules! change_app {
        ($key:literal, $field:ident) => {{
            if before.app.$field != after.app.$field {
                pending.insert(("app", $key), after.app.$field.encode());
            }
        }};
    }
    app_keys!(change_app);
    if before.root_active_account_id != after.root_active_account_id {
        pending.insert(
            ("General", "activeAccountId"),
            quote(&after.root_active_account_id, false),
        );
    }
    if before.accounts != after.accounts {
        let mut list = Vec::with_capacity(after.accounts.len());
        for account in &after.accounts {
            let mut object = originals.get(&account.id).cloned().unwrap_or_default();
            object.insert("id".to_string(), Value::String(account.id.clone()));
            object.insert(
                "serverUrl".to_string(),
                Value::String(account.server_url.clone()),
            );
            object.insert(
                "loginName".to_string(),
                Value::String(account.login_name.clone()),
            );
            object.insert(
                "displayName".to_string(),
                Value::String(account.display_name.clone()),
            );
            object.insert("userId".to_string(), Value::String(account.user_id.clone()));
            object.insert(
                "talkCapabilities".to_string(),
                Value::Object(account.talk_capabilities.clone()),
            );
            list.push(Value::Object(object));
        }
        let json = serde_json::to_string(&Value::Array(list))
            .expect("serializing a JSON value cannot fail");
        pending.insert(("accounts", "list"), quote(&json, true));
    }
    pending
}

fn append(out: &mut Vec<u8>, key: &[u8], value: &[u8], newline: &[u8]) {
    if !out.is_empty() && !out.ends_with(b"\n") {
        out.extend_from_slice(newline);
    }
    out.extend_from_slice(key);
    out.push(b'=');
    out.extend_from_slice(value);
    out.extend_from_slice(newline);
}

fn flush(
    out: &mut Vec<u8>,
    pending: &mut BTreeMap<(&'static str, &'static str), String>,
    group: &[u8],
    newline: &[u8],
) {
    let keys: Vec<(&'static str, &'static str)> = pending
        .keys()
        .filter(|(pending_group, _)| pending_group.as_bytes() == group)
        .copied()
        .collect();
    for key in keys {
        if let Some(value) = pending.remove(&key) {
            append(out, key.1.as_bytes(), value.as_bytes(), newline);
        }
    }
}

pub(crate) fn patch(
    original: &[u8],
    input: &[Line<'_>],
    mut pending: BTreeMap<(&'static str, &'static str), String>,
    replace_id: Option<&str>,
) -> Vec<u8> {
    let newline: &[u8] = if original.windows(2).any(|pair| pair == b"\r\n") {
        b"\r\n"
    } else {
        b"\n"
    };
    let mut out = Vec::with_capacity(original.len() + pending.len() * 24);
    if original.starts_with(BOM) {
        out.extend_from_slice(BOM);
    }
    // Loading uses the last occurrence. Once a changed key is written,
    // omit all its later copies, even across repeated section headers.
    let changed = pending.keys().copied().collect::<Vec<_>>();
    let mut group: &[u8] = b"";
    for line in input {
        if let Some(replace_id) = replace_id
            && line.key == replace_id.as_bytes()
            && (line.group == CREDENTIAL_GROUP || line.group == FALLBACK_GROUP)
        {
            continue;
        }
        if group != line.group {
            flush(&mut out, &mut pending, group, newline);
            group = line.group;
        }
        let found = changed
            .iter()
            .find(|(pending_group, pending_key)| {
                pending_group.as_bytes() == group && pending_key.as_bytes() == line.key
            })
            .copied();
        if let Some(key) = found {
            if let Some(value) = pending.remove(&key) {
                append(&mut out, line.key, value.as_bytes(), newline);
            }
        } else {
            out.extend_from_slice(line.raw);
        }
    }
    flush(&mut out, &mut pending, group, newline);
    while !pending.is_empty() {
        let pending_group = pending.keys().next().expect("non-empty pending").0;
        let group_bytes = pending_group.as_bytes();
        if !out.is_empty() && !out.ends_with(b"\n") {
            out.extend_from_slice(newline);
        }
        out.push(b'[');
        out.extend_from_slice(group_bytes);
        out.push(b']');
        out.extend_from_slice(newline);
        flush(&mut out, &mut pending, group_bytes, newline);
    }
    out
}

pub(crate) fn count_newlines(data: &[u8]) -> usize {
    data.iter().filter(|&&byte| byte == b'\n').count()
}
