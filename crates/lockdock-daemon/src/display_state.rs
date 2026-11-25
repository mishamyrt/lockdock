use std::collections::HashMap;

use lockdock_display::{DisplayId, DisplayInfo};
use lockdock_ipc::State;

use crate::display_lock::lock_target;
use crate::{Error, Result};

pub(crate) struct DisplaySnapshot {
    pub(crate) displays: Vec<DisplayId>,
    pub(crate) info: HashMap<DisplayId, DisplayInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DisplayIdentity {
    pub(crate) is_builtin: bool,
    pub(crate) vendor_number: u32,
    pub(crate) model_number: u32,
    pub(crate) serial_number: u32,
}

impl DisplaySnapshot {
    pub(crate) fn refresh_info(&mut self) -> Result<()> {
        self.info = lockdock_display::load_display_info()?;
        Ok(())
    }
}

pub(crate) fn build_state(
    snapshot: &DisplaySnapshot,
    current: DisplayId,
) -> Result<State> {
    let location = snapshot
        .displays
        .iter()
        .position(|id| *id == current)
        .ok_or_else(|| Error::Operation("invalid display status".to_owned()))?;
    let target = lock_target().and_then(|display_id| {
        snapshot.displays.iter().position(|display| *display == display_id)
    });

    Ok(State {
        displays: snapshot
            .displays
            .iter()
            .map(|display_id| display_label(*display_id, &snapshot.info))
            .collect(),
        location,
        target,
    })
}

fn display_label(
    display_id: DisplayId,
    info: &HashMap<DisplayId, DisplayInfo>,
) -> String {
    let Some(info) = info.get(&display_id) else {
        return format!("Display-{display_id}");
    };

    if info.is_builtin {
        return "Built-in Display".to_owned();
    }

    if info.name.is_empty() {
        format!("Display-{display_id}")
    } else {
        info.name.clone()
    }
}

pub(crate) fn display_identity(
    display_id: DisplayId,
    info: &HashMap<DisplayId, DisplayInfo>,
) -> Result<DisplayIdentity> {
    let Some(info) = info.get(&display_id) else {
        return Err(missing_identity());
    };

    let identity = DisplayIdentity {
        is_builtin: info.is_builtin,
        vendor_number: info.vendor_number,
        model_number: info.model_number,
        serial_number: info.serial_number,
    };

    if display_identity_is_valid(&identity) {
        Ok(identity)
    } else {
        Err(missing_identity())
    }
}

fn missing_identity() -> Error {
    Error::Operation("could not identify target display".to_owned())
}

pub(crate) fn find_active_display_by_identity(
    identity: &DisplayIdentity,
    snapshot: &DisplaySnapshot,
) -> Option<DisplayId> {
    if !display_identity_is_valid(identity) {
        return None;
    }

    let mut matched = None;
    for &id in &snapshot.displays {
        // A display missing from a partial profiler result might also match.
        snapshot.info.get(&id)?;
        if display_identity(id, &snapshot.info).as_ref().ok() == Some(identity) {
            if matched.is_some() {
                return None;
            }
            matched = Some(id);
        }
    }
    matched
}

pub(crate) fn display_identity_is_valid(identity: &DisplayIdentity) -> bool {
    identity.is_builtin
        || identity.vendor_number != 0
        || identity.model_number != 0
        || identity.serial_number != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_only_unambiguous_display_identities() {
        let info = DisplayInfo {
            name: String::new(),
            is_builtin: false,
            vendor_number: 1,
            model_number: 2,
            serial_number: 0,
        };
        let mut snapshot = DisplaySnapshot {
            displays: vec![7, 9],
            info: HashMap::from([(7, info.clone())]),
        };
        let identity = display_identity(7, &snapshot.info).unwrap();
        assert_eq!(find_active_display_by_identity(&identity, &snapshot), None);
        snapshot.info.insert(9, info);
        assert_eq!(find_active_display_by_identity(&identity, &snapshot), None);
        snapshot.displays.remove(0);
        assert_eq!(find_active_display_by_identity(&identity, &snapshot), Some(9));
    }

    #[test]
    fn reports_current_display_when_dock_becomes_available() {
        let snapshot = DisplaySnapshot { displays: vec![7], info: HashMap::new() };
        assert!(build_state(&snapshot, 3).is_err());
        let state = build_state(&snapshot, 7).unwrap();
        assert_eq!(state.displays, ["Display-7"]);
        assert_eq!(state.location, 0);
    }
}
