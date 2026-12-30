//! Exhaustive TLA+ model checking (`kla`) for `PlaintextPolicy` and `Dialect`.

use kla::{Disabled, Explore, Machine};

use crate::dialect::Dialect;
use crate::patches::{BoltPatch, BoltPatches};
use crate::tls::{startup_plaintext_policy, PlaintextPolicy};
use crate::version::BoltVersion;

// ---------------------------------------------------------------------------
// PlaintextPolicy (exhaustive 8-case property verification)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct PolicyModel {
    bind_loopback: bool,
    tls_configured: bool,
    allow_plaintext: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum PolicyToggle {
    Loopback,
    Tls,
    AllowPlaintext,
}

impl Machine for PolicyModel {
    type Event = PolicyToggle;
    type Output = ();

    fn step(&mut self, event: Self::Event, _: &mut Vec<()>) -> Result<(), Disabled> {
        match event {
            PolicyToggle::Loopback => self.bind_loopback = !self.bind_loopback,
            PolicyToggle::Tls => self.tls_configured = !self.tls_configured,
            PolicyToggle::AllowPlaintext => self.allow_plaintext = !self.allow_plaintext,
        }
        Ok(())
    }

    fn invariant(&self) -> Result<(), &'static str> {
        let policy = startup_plaintext_policy(
            self.bind_loopback,
            self.tls_configured,
            self.allow_plaintext,
        );
        let allows_plaintext = matches!(
            policy,
            PlaintextPolicy::Serve {
                plaintext_allowed: true
            } | PlaintextPolicy::WarnAndServePlaintext
        );
        let warns = matches!(policy, PlaintextPolicy::WarnAndServePlaintext);
        let refuses = matches!(policy, PlaintextPolicy::Refuse);
        if self.bind_loopback && (refuses || warns || !allows_plaintext) {
            return Err("LoopbackServesPlaintextSilently");
        }
        if allows_plaintext && !(self.bind_loopback || self.allow_plaintext) {
            return Err("PlaintextRequiresLoopbackOrOptIn");
        }
        if !self.bind_loopback && !self.tls_configured && !self.allow_plaintext && !refuses {
            return Err("UnprotectedNonLoopbackMustRefuse");
        }
        if !self.bind_loopback && self.allow_plaintext && !warns {
            return Err("NonLoopbackOptInMustWarn");
        }
        Ok(())
    }
}

impl Explore for PolicyModel {
    fn events(&self, out: &mut Vec<Self::Event>) {
        out.extend([
            PolicyToggle::Loopback,
            PolicyToggle::Tls,
            PolicyToggle::AllowPlaintext,
        ]);
    }
}

#[test]
fn kla_plaintext_policy_exhaustive_matrix() {
    let init = PolicyModel {
        bind_loopback: false,
        tls_configured: false,
        allow_plaintext: false,
    };
    let stats = kla::checker(init)
        .exact()
        .max_states(1_000)
        .check()
        .unwrap();
    assert_eq!(stats.distinct, 8);
}

// ---------------------------------------------------------------------------
// Dialect (V4_4 patches vs V5_4 patch-free invariant)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DialectModel {
    dialect: Dialect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum PatchOffer {
    None,
    Utc,
    Unknown,
}

impl Machine for DialectModel {
    type Event = PatchOffer;
    type Output = Option<Vec<&'static str>>;

    fn step(&mut self, event: Self::Event, out: &mut Vec<Self::Output>) -> Result<(), Disabled> {
        let requested = match event {
            PatchOffer::None => BoltPatches::default(),
            PatchOffer::Utc => BoltPatches::from_hello(["utc"]),
            PatchOffer::Unknown => BoltPatches::from_hello(["unknown"]),
        };
        out.push(self.dialect.negotiate_patches(requested));
        Ok(())
    }

    fn invariant(&self) -> Result<(), &'static str> {
        match self.dialect {
            Dialect::V4_4 { patches } => {
                if self.dialect.utc_datetime_structures() != patches.applies(BoltPatch::Utc) {
                    return Err("V44UtcTracksPatch");
                }
            }
            Dialect::V5_4 => {
                if !self.dialect.utc_datetime_structures() {
                    return Err("V54AlwaysUtc");
                }
            }
            Dialect::V6_0 => {
                if !self.dialect.utc_datetime_structures() {
                    return Err("V60AlwaysUtc");
                }
            }
        }
        Ok(())
    }
}

impl Explore for DialectModel {
    fn events(&self, out: &mut Vec<Self::Event>) {
        out.extend([PatchOffer::None, PatchOffer::Utc, PatchOffer::Unknown]);
    }

    fn transition(
        &self,
        event: &Self::Event,
        next: &Self,
        out: &[Self::Output],
    ) -> Result<(), &'static str> {
        let expected = match (self.dialect, event) {
            (Dialect::V4_4 { .. }, PatchOffer::Utc) => Some(vec!["utc"]),
            (Dialect::V4_4 { .. }, PatchOffer::None | PatchOffer::Unknown)
            | (Dialect::V5_4, _)
            | (Dialect::V6_0, _) => None,
        };
        if out != [expected] {
            return Err("EchoedPatchesMatchDialect");
        }
        if self.dialect == Dialect::V5_4 && next.dialect != Dialect::V5_4 {
            return Err("V54IgnoresPatches");
        }
        Ok(())
    }
}

#[test]
fn kla_dialect_exhaustive_check() {
    let stats_44 = kla::checker(DialectModel {
        dialect: Dialect::for_version(BoltVersion::V4_4),
    })
    .exact()
    .max_states(1_000)
    .check()
    .unwrap();
    assert_eq!(stats_44.distinct, 2);

    let stats_54 = kla::checker(DialectModel {
        dialect: Dialect::for_version(BoltVersion::V5_4),
    })
    .exact()
    .max_states(1_000)
    .check()
    .unwrap();
    assert_eq!(stats_54.distinct, 1);
}
