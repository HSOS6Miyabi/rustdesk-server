//! Pure ordinary configuration state shared by production persistence and local tests.
#[derive(Debug)]
pub(crate) struct SaveState {
    floor: bool,
    confirmed: Option<bool>,
    trusted: bool,
}

impl SaveState {
    pub(crate) fn new(floor: bool, confirmed: Option<bool>) -> Self {
        Self {
            floor,
            confirmed,
            trusted: true,
        }
    }
    pub(crate) fn initial(&self) -> bool {
        self.floor || self.confirmed.unwrap_or(false)
    }
    pub(crate) fn permits(&self, requested: bool) -> bool {
        !self.floor || requested
    }
    pub(crate) fn begin_save(&mut self, requested: bool) -> bool {
        if self.trusted && self.confirmed == Some(requested) {
            false
        } else {
            self.trusted = false;
            true
        }
    }
    pub(crate) fn confirm(&mut self, requested: bool) {
        self.confirmed = Some(requested);
        self.trusted = true;
    }
}

#[cfg(test)]
mod tests {
    use super::SaveState;
    #[test]
    fn strict_floor_and_default() {
        for saved in [None, Some(false), Some(true)] {
            let state = SaveState::new(true, saved);
            assert!(state.initial());
            assert!(!state.permits(false));
            assert!(state.permits(true));
        }
        assert!(!SaveState::new(false, None).initial());
        assert!(SaveState::new(false, Some(true)).initial());
        assert!(SaveState::new(false, Some(true)).permits(false));
    }
    #[test]
    fn writes_only_when_necessary_and_recovers_after_uncertainty() {
        let mut state = SaveState::new(false, None);
        assert!(state.begin_save(true));
        state.confirm(true);
        assert!(!state.begin_save(true));
        assert!(state.begin_save(false));
        assert!(state.initial());
        assert!(state.begin_save(true));
        state.confirm(true);
        assert!(!state.begin_save(true));
        assert!(state.begin_save(false));
        state.confirm(false);
        assert!(!state.initial());
        assert!(!state.begin_save(false));
    }
}
