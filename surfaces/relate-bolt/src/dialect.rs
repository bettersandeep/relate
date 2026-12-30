//! The connection's negotiated dialect (ADR-0329, ADR-0484) and its
//! capability methods: Bolt 4.4 carries negotiated `patch_bolt` patches;
//! Bolt 5.4 carries none. Bolt 6.0 (ADR-1018) carries the 6.0 capability
//! list. A leaf beside `version`.

use crate::patches::{BoltPatch, BoltPatches};
use crate::version::BoltVersion;

/// The connection's negotiated dialect (ADR-0329, ADR-0484, ADR-1018).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Dialect {
    /// Bolt 4.4 with its negotiated `patch_bolt` set (ADR-0329).
    V4_4 { patches: BoltPatches },
    /// Bolt 5.4 (ADR-0484): no `patch_bolt` axis exists at 5.x.
    V5_4,
    /// Bolt 6.0 (ADR-1018): the capability list below.
    V6_0,
}

impl Dialect {
    /// The initial dialect for `version`, with no patches negotiated yet.
    pub(crate) const fn for_version(version: BoltVersion) -> Self {
        match version {
            BoltVersion::V4_4 => Self::V4_4 {
                patches: BoltPatches::NONE,
            },
            BoltVersion::V5_4 => Self::V5_4,
            BoltVersion::V6_0 => Self::V6_0,
        }
    }

    /// The negotiated Bolt version.
    pub(crate) const fn version(self) -> BoltVersion {
        match self {
            Self::V4_4 { .. } => BoltVersion::V4_4,
            Self::V5_4 => BoltVersion::V5_4,
            Self::V6_0 => BoltVersion::V6_0,
        }
    }

    /// Whether this dialect speaks the 5.x session protocol (ADR-0484).
    pub(crate) fn speaks_5x(self) -> bool {
        self.version().speaks_5x()
    }

    /// Whether the ending SUCCESS carries the `statuses` list beside the
    /// legacy notifications at 5.4 (ADR-0941) and on its own at 6.0
    /// ([`Dialect::carries_statuses_summary`]): any 5.x-protocol connection,
    /// so a 4.4 connection's summary stays exactly what it was.
    pub(crate) fn carries_gql_statuses(self) -> bool {
        self.speaks_5x()
    }

    /// Apply negotiated `patch_bolt` patches on Bolt 4.4 and return the
    /// HELLO SUCCESS metadata names; a no-op returning `None` on Bolt 5.4
    /// and Bolt 6.0, which have no `patch_bolt` axis.
    pub(crate) fn negotiate_patches(
        &mut self,
        requested: BoltPatches,
    ) -> Option<Vec<&'static str>> {
        match self {
            Self::V4_4 { patches } => {
                *patches = requested;
                patches.hello_metadata()
            }
            Self::V5_4 | Self::V6_0 => None,
        }
    }

    /// Whether the UTC DateTime structures `0x49`/`0x69` apply on this
    /// connection: negotiated through the 4.4 `utc` patch (ADR-0329) or
    /// unconditionally on a 5.x connection (ADR-0484 decision 7) and on
    /// Bolt 6.0, which rides the same value set (ADR-1018).
    pub(crate) fn utc_datetime_structures(self) -> bool {
        match self {
            Self::V4_4 { patches } => patches.applies(BoltPatch::Utc),
            Self::V5_4 => true,
            Self::V6_0 => true,
        }
    }

    /// Whether the graph structures carry element-id fields (ADR-0484
    /// decision 6): the 5.x structures do, the 4.4 ones do not.
    pub(crate) fn element_ids(self) -> bool {
        self.speaks_5x()
    }

    #[cfg(test)]
    pub(crate) fn plain_44() -> Self {
        Self::for_version(BoltVersion::V4_4)
    }

    #[cfg(test)]
    pub(crate) fn utc_44() -> Self {
        Self::V4_4 {
            patches: BoltPatches::utc(),
        }
    }

    #[cfg(test)]
    pub(crate) fn at_5_4() -> Self {
        Self::for_version(BoltVersion::V5_4)
    }

    #[cfg(test)]
    pub(crate) fn at_6_0() -> Self {
        Self::for_version(BoltVersion::V6_0)
    }

    // The 6.0 capability list (ADR-1018 decision 4): each 6.0 difference is
    // one named capability, and each reads the one exhaustive predicate
    // below, so a new version answers every capability in one place and no
    // 6.0 behavior reads a version directly. The manifest path is selected
    // by the first-slot marker, not the dialect, so it has no capability
    // here.

    /// Whether this dialect carries the Bolt 6.0 capability set (ADR-1018
    /// decision 4): the one exhaustive match every 6.0 capability reads, so
    /// a new version declares its answer here once.
    fn carries_6_0(self) -> bool {
        match self {
            Self::V4_4 { .. } => false,
            Self::V5_4 => false,
            Self::V6_0 => true,
        }
    }

    /// Whether the HELLO SUCCESS carries `protocol_version` (ADR-1018
    /// decision 5).
    pub(crate) fn carries_protocol_version(self) -> bool {
        self.carries_6_0()
    }

    /// Whether the LOGON SUCCESS carries `advertised_address` (ADR-1018
    /// decision 5).
    pub(crate) fn carries_advertised_address(self) -> bool {
        self.carries_6_0()
    }

    /// Whether the BEGIN and RUN SUCCESS carry `db`, the resolved
    /// namespace (ADR-1018 decision 5): a BEGIN, and the RUN of an
    /// autocommit statement whose transaction has none.
    pub(crate) fn carries_session_db(self) -> bool {
        self.carries_6_0()
    }

    /// Whether FAILURE carries the GQL fields — `neo4j_code`,
    /// `gql_status`, `description`, `diagnostic_record` and `cause` —
    /// instead of the classic `code` (ADR-1018 decision 6).
    pub(crate) fn carries_gql_failure(self) -> bool {
        self.carries_6_0()
    }

    /// Whether the ending SUCCESS is the `statuses` summary alone —
    /// always present, never beside the legacy `notifications`
    /// (ADR-1018 decision 7). Bolt 5.4 carries the `statuses` list beside
    /// the legacy notifications ([`Dialect::carries_gql_statuses`]).
    pub(crate) fn carries_statuses_summary(self) -> bool {
        self.carries_6_0()
    }

    /// Whether a notification entry inside `statuses` uses the GQL keys —
    /// `diagnostic_record`, `gql_status`, `neo4j_code`, `description`,
    /// `status_description`, `title` — instead of the 5.4 legacy keys
    /// (ADR-1018 decision 8), and the filter's
    /// `notifications_disabled_classifications` key is accepted beside
    /// `notifications_disabled_categories`.
    pub(crate) fn uses_gql_notification_keys(self) -> bool {
        self.carries_6_0()
    }

    /// Whether a Vector encodes as the `0x56` structure with an element
    /// type and a big-endian payload, instead of the string form
    /// (ADR-1018 decision 9).
    pub(crate) fn carries_vector(self) -> bool {
        self.carries_6_0()
    }

    /// Whether a value the dialect cannot carry encodes as the `0x3F`
    /// `UnsupportedType` structure instead of the canonical UUID string
    /// (ADR-1018 decision 9).
    pub(crate) fn carries_unsupported_type(self) -> bool {
        self.carries_6_0()
    }
}
