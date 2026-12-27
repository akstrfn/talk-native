//! Explicit-path desktop profile store and legacy credential-source handling.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::codec;
use super::model::{AccountChange, DesktopProfile, LegacySource, SettingsError};
use super::storage;

#[derive(Clone, Debug)]
pub struct SettingsStore {
    file: PathBuf,
}

impl SettingsStore {
    /// Explicit file path only: no ambient profile discovery, secondary search
    /// or fallback location.
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self { file: file.into() }
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    /// Read the profile without mutating the file. A missing file is an empty
    /// default profile.
    pub fn load(&self) -> Result<DesktopProfile, SettingsError> {
        let data = storage::read_file(&self.file)?;
        let input = codec::parse_lines(&data)?;
        codec::profile(&input, None)
    }

    /// Commit only changed keys, preserving unknown lines and account
    /// extensions.
    ///
    /// A stale snapshot or malformed current file is not overwritten. The
    /// optional credential change runs under the cooperating-writer lock after
    /// the replacement text has been validated, and is compensated if the
    /// later re-read or write fails.
    pub fn save(
        &self,
        before: &DesktopProfile,
        after: &DesktopProfile,
        mut change: Option<&mut dyn AccountChange>,
    ) -> Result<(), SettingsError> {
        if let Some(callback) = change.as_mut()
            && !super::valid_credential_id(callback.id())
        {
            return Err(SettingsError::Invalid);
        }
        if change.is_none() && before == after && storage::valid_path(&self.file) {
            return Ok(());
        }
        let replace_id = change.as_mut().map(|callback| callback.id().to_string());
        storage::update_file(
            &self.file,
            |data| {
                let input = codec::parse_lines(data)?;
                let mut originals = BTreeMap::new();
                let current = codec::profile(&input, Some(&mut originals))?;
                if &current != before {
                    return Err(SettingsError::Conflict);
                }
                let pending = codec::changes(before, after, &mut originals);
                let output = codec::patch(data, &input, pending, replace_id.as_deref());
                if output.len() > codec::MAX_BYTES
                    || codec::count_newlines(&output) > codec::MAX_LINES
                {
                    return Err(SettingsError::Invalid);
                }
                let check = codec::parse_lines(&output)?;
                let checked = codec::profile(&check, None)?;
                if &checked != after {
                    return Err(SettingsError::Invalid);
                }
                Ok(output)
            },
            change,
        )
    }

    /// Read one legacy plaintext credential source without mutating the file.
    pub fn read_legacy(&self, id: &str, source: LegacySource) -> Result<String, SettingsError> {
        if !codec::valid_legacy_id(id) {
            return Err(SettingsError::Invalid);
        }
        let data = storage::read_file(&self.file)?;
        let input = codec::parse_lines(&data)?;
        let group: &[u8] = match source {
            LegacySource::Credentials => codec::CREDENTIAL_GROUP,
            LegacySource::Fallback => codec::FALLBACK_GROUP,
        };
        let mut found = false;
        let mut raw: &[u8] = b"";
        for line in &input {
            if line.group == group && line.key == id.as_bytes() {
                if found {
                    return Err(SettingsError::Invalid);
                }
                found = true;
                raw = line.value;
            }
        }
        codec::legacy_string(raw)
    }

    /// Remove unchanged legacy plaintext sources for `id` after `verify`
    /// confirms the verified credential is safely stored elsewhere.
    ///
    /// The verification callback runs while the cooperating-writer lock is
    /// held, and the file is re-read afterwards so a source changed during the
    /// operation is never deleted. The callback must not re-enter this store.
    pub fn migrate_legacy<F>(&self, id: &str, mut verify: F) -> Result<(), SettingsError>
    where
        F: FnMut(&str) -> bool,
    {
        if !super::valid_credential_id(id) {
            return Err(SettingsError::Invalid);
        }
        storage::update_file(
            &self.file,
            |data| {
                let input = codec::parse_lines(data)?;
                let current = codec::profile(&input, None)?;
                if !current.accounts.iter().any(|account| account.id == id) {
                    return Err(SettingsError::Invalid);
                }
                let mut source = String::new();
                let mut output = Vec::with_capacity(data.len());
                let mut offset = 0usize;
                let mut legacy_seen = false;
                let mut fallback_seen = false;
                for line in &input {
                    let credentials = line.group == b"credentials";
                    let fallback = line.group == b"credentialStoreFallback";
                    if line.key != id.as_bytes() || (!credentials && !fallback) {
                        continue;
                    }
                    let seen = if credentials {
                        &mut legacy_seen
                    } else {
                        &mut fallback_seen
                    };
                    if std::mem::replace(seen, true) {
                        return Err(SettingsError::Invalid);
                    }
                    let value = codec::legacy_string(line.value)?;
                    if !value.is_empty() {
                        if !source.is_empty() && value != source {
                            return Err(SettingsError::Conflict);
                        }
                        source = value;
                    }
                    output.extend_from_slice(&data[offset..line.start]);
                    offset = line.start + line.raw.len();
                }
                if source.is_empty() {
                    return Ok(data.to_vec());
                }
                output.extend_from_slice(&data[offset..]);
                if !verify(&source) {
                    return Err(SettingsError::Invalid);
                }
                Ok(output)
            },
            None,
        )
    }
}

/// Generate a random RFC 4122 version-4 / variant-1 account identifier.
pub fn new_account_id() -> Result<String, SettingsError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| SettingsError::Io)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut uuid = String::with_capacity(36);
    for (index, &byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            uuid.push('-');
        }
        uuid.push(HEX[usize::from(byte >> 4)] as char);
        uuid.push(HEX[usize::from(byte & 15)] as char);
    }
    Ok(uuid)
}
