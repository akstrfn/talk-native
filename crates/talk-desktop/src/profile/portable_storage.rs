//! Hosts without a native profile store can still use the model and codec.
//! Fail storage requests explicitly to avoid fallback to an insecure store.

use std::path::Path;

use super::super::model::{AccountChange, SettingsError};

pub(crate) fn read_file(_path: &Path) -> Result<Vec<u8>, SettingsError> {
    Err(SettingsError::Io)
}

pub(crate) fn update_file<F>(
    _path: &Path,
    _transform: F,
    _change: Option<&mut dyn AccountChange>,
) -> Result<(), SettingsError>
where
    F: FnOnce(&[u8]) -> Result<Vec<u8>, SettingsError>,
{
    Err(SettingsError::Io)
}
