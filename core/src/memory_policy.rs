//! Opting a deployment into letting direct-chat memories reach group turns.
//!
//! `Origin::Private` is left out of [`Origin::group_visible`] on purpose: what
//! someone told the bot one-to-one was said to an audience of one, and a group
//! turn puts it in front of everyone in the room. That default stays — a
//! deployment that wants the wider set has to ask for it by name.
//!
//! Everything here is additive. A caller that never reaches for
//! [`MemoryRequest::including_private_origins`] gets exactly the rows it used to
//! get, and the set returned by [`Origin::group_visible`] does not change.

use crate::agent::MemoryRequest;
use crate::db::entity::memory::Origin;
use crate::db::sea::ops::memory::VisibilityCtx;

impl Origin {
    /// The group-injectable set with `Private` put back.
    ///
    /// The boundary is moved, not removed: it still exists in
    /// [`Origin::group_visible`], and this is a separate name so that widening
    /// it is a decision somebody typed out rather than a default that drifted.
    pub fn group_visible_including_private() -> &'static [Origin] {
        &[Origin::Group, Origin::Admin, Origin::Legacy, Origin::Private]
    }
}

impl VisibilityCtx {
    /// What the model may see about someone in a group, on a deployment that
    /// carries direct-chat memories into group turns.
    ///
    /// Same as [`VisibilityCtx::group_injection`] apart from the origins it
    /// admits; `include_owner_only` follows the readable/injectable split that
    /// already holds everywhere else.
    pub fn group_injection_including_private() -> Self {
        Self {
            origins: Some(Origin::group_visible_including_private().to_vec()),
            include_owner_only: true,
        }
    }
}

impl MemoryRequest {
    /// Widen a group request to include what was stored in a direct chat with
    /// the same person.
    ///
    /// Only ever widens: a request with no origin filter (the private-chat
    /// constructors) already sees every origin, and filtering it down to the
    /// group set would hide rows it used to show. `include_owner_only` is
    /// untouched, so the operator's private notes stay as visible to the model
    /// — and as invisible to the person — as they were.
    pub fn including_private_origins(mut self) -> Self {
        if self.subject_visibility.origins.is_some() {
            self.subject_visibility.origins =
                Some(Origin::group_visible_including_private().to_vec());
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::MemorySubjectRef;

    fn origins_of(request: &MemoryRequest) -> Option<Vec<Origin>> {
        request.subject_visibility.origins.clone()
    }

    #[test]
    fn the_wider_set_is_the_strict_set_plus_private() {
        let wider = Origin::group_visible_including_private();
        for origin in Origin::group_visible() {
            assert!(wider.contains(origin), "{origin:?} must survive the opt-in");
        }
        assert!(wider.contains(&Origin::Private));
        assert!(!wider.contains(&Origin::Desktop));
        // Asking for the wider set must not move the default one.
        assert!(!Origin::group_visible().contains(&Origin::Private));
    }

    #[test]
    fn opt_in_widens_a_group_request() {
        let strict = MemoryRequest::channel_group(None, Vec::new(), 512);
        let strict_origins = origins_of(&strict).expect("group requests filter origins");
        assert!(!strict_origins.contains(&Origin::Private));

        let owner_only = strict.subject_visibility.include_owner_only;

        let relaxed = strict.including_private_origins();
        let relaxed_origins = origins_of(&relaxed).expect("still filtered, just wider");
        assert!(relaxed_origins.contains(&Origin::Private));
        assert!(relaxed_origins.contains(&Origin::Group));
        assert_eq!(
            relaxed.subject_visibility.include_owner_only, owner_only,
            "widening who a row reaches must not change who inside it is reading"
        );
    }

    #[test]
    fn opt_in_leaves_an_unfiltered_request_unfiltered() {
        let direct = MemoryRequest::channel_direct(
            MemorySubjectRef::from_channel_user("channel", 1, None),
            512,
        );
        assert!(origins_of(&direct).is_none());

        let direct = direct.including_private_origins();
        assert!(
            origins_of(&direct).is_none(),
            "a request that sees every origin must not be narrowed by the opt-in"
        );
    }
}
