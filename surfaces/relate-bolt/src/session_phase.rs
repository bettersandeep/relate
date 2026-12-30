//! Pure Bolt session phase machine: owns Bolt state names, breach rules,
//! pre-auth decode limits, and dispatch routing once so production dispatch
//! and exhaustive model checking share the exact same logic.

use crate::packstream::DecodeLimit;
use crate::requests::Message;
use crate::version::BoltVersion;

/// Pure phase projection of an open Bolt session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum OpenPhase {
    Ready,
    Streaming,
    InTx { has_results: bool },
    Failed,
}

impl OpenPhase {
    pub(crate) const fn state_name(self) -> &'static str {
        match self {
            Self::Ready => "READY",
            Self::Streaming => "STREAMING",
            Self::InTx { has_results: false } => "IN_TRANSACTION",
            Self::InTx { has_results: true } => "TX_STREAMING",
            Self::Failed => "FAILED",
        }
    }

    pub(crate) const fn is_breach(self, message: Message) -> bool {
        match self {
            Self::Ready => matches!(
                message,
                Message::Commit
                    | Message::Rollback
                    | Message::Pull
                    | Message::Discard
                    | Message::Logon
            ),
            Self::Streaming => {
                matches!(
                    message,
                    Message::Commit | Message::Rollback | Message::Logon
                )
            }
            Self::InTx { has_results: false } => matches!(
                message,
                Message::Begin | Message::Pull | Message::Discard | Message::Logon
            ),
            Self::InTx { has_results: true } => matches!(message, Message::Begin | Message::Logon),
            Self::Failed => false,
        }
    }
}

/// Pure phase projection of the outer session lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SessionPhase {
    AwaitingHello,
    HelloRejected,
    AwaitingLogon(OpenPhase),
    Open(OpenPhase),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum InitialGate {
    AwaitingHello,
    OpenReady,
}

impl InitialGate {
    #[cfg(test)]
    pub(crate) const fn phase(self) -> SessionPhase {
        match self {
            Self::AwaitingHello => SessionPhase::AwaitingHello,
            Self::OpenReady => SessionPhase::Open(OpenPhase::Ready),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum UndecodableDecision {
    UnauthorizedClose,
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum OverBudgetDecision {
    Ignore,
    UnauthorizedClose,
    CloseFailure,
    FailSession,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RequestDecision {
    Handle,
    Ignore,
    Close,
    UnauthorizedClose,
    Breach { state: &'static str },
}

impl SessionPhase {
    pub(crate) const fn initial_gate(version: BoltVersion, auth_none: bool) -> InitialGate {
        match (version, auth_none) {
            (BoltVersion::V4_4, true) => InitialGate::OpenReady,
            (BoltVersion::V4_4, false) | (BoltVersion::V5_4, _) | (BoltVersion::V6_0, _) => {
                InitialGate::AwaitingHello
            }
        }
    }

    pub(crate) const fn decode_limit(self) -> DecodeLimit {
        match self {
            Self::Open(_) => DecodeLimit::Open,
            Self::AwaitingHello | Self::HelloRejected | Self::AwaitingLogon(_) => {
                DecodeLimit::PreAuth
            }
        }
    }

    pub(crate) const fn decide_undecodable(self) -> UndecodableDecision {
        match self {
            Self::AwaitingHello => UndecodableDecision::UnauthorizedClose,
            Self::HelloRejected | Self::AwaitingLogon(_) | Self::Open(_) => {
                UndecodableDecision::Close
            }
        }
    }

    pub(crate) const fn decide_over_budget(
        self,
        interruptible: bool,
        ignored_while_failed: bool,
        queued_ahead_of_reset: bool,
    ) -> OverBudgetDecision {
        match self {
            Self::AwaitingHello => OverBudgetDecision::UnauthorizedClose,
            Self::HelloRejected => OverBudgetDecision::Ignore,
            Self::AwaitingLogon(_) => {
                if queued_ahead_of_reset && interruptible {
                    OverBudgetDecision::Ignore
                } else {
                    OverBudgetDecision::CloseFailure
                }
            }
            Self::Open(open) => {
                if (queued_ahead_of_reset && interruptible)
                    || (matches!(open, OpenPhase::Failed) && ignored_while_failed)
                {
                    OverBudgetDecision::Ignore
                } else {
                    OverBudgetDecision::FailSession
                }
            }
        }
    }

    pub(crate) const fn state_name(self) -> &'static str {
        match self {
            Self::AwaitingHello | Self::HelloRejected | Self::AwaitingLogon(_) => "AUTHENTICATION",
            Self::Open(open) => open.state_name(),
        }
    }

    pub(crate) fn decide_request(
        self,
        message: Message,
        queued_ahead_of_reset: bool,
    ) -> RequestDecision {
        match self {
            Self::AwaitingHello => match message {
                Message::Hello => RequestDecision::Handle,
                Message::Goodbye => RequestDecision::Close,
                _ => RequestDecision::UnauthorizedClose,
            },
            Self::HelloRejected => match message {
                Message::Hello => RequestDecision::Breach {
                    state: self.state_name(),
                },
                Message::Goodbye => RequestDecision::Close,
                _ => RequestDecision::Ignore,
            },
            Self::AwaitingLogon(_) => match message {
                Message::Goodbye => RequestDecision::Close,
                Message::Logon => {
                    if queued_ahead_of_reset && !message.never_interrupted() {
                        RequestDecision::Ignore
                    } else {
                        RequestDecision::Handle
                    }
                }
                _ => RequestDecision::Breach {
                    state: self.state_name(),
                },
            },
            Self::Open(open) => {
                if queued_ahead_of_reset && !message.never_interrupted() {
                    return RequestDecision::Ignore;
                }
                if matches!(open, OpenPhase::Failed) && message.ignored_while_failed() {
                    return RequestDecision::Ignore;
                }
                if open.is_breach(message) {
                    return RequestDecision::Breach {
                        state: self.state_name(),
                    };
                }
                if message == Message::Goodbye {
                    return RequestDecision::Close;
                }
                RequestDecision::Handle
            }
        }
    }
}
