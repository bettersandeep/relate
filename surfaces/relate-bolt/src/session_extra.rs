//! The transaction-scoped request state (ADR-0484 decision 8, ADR-0692,
//! ADR-0742): the BEGIN-carried [`TxSettings`] bundle, BEGIN/RUN extra
//! decodes, and per-statement connection arming.

use relate::Connection;

use crate::fields::{metadata_notifications_failure, NotificationConfig, StatementSettings};
use crate::packstream::Pack;

use super::SessionMeta;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TxSettings {
    pub(super) notifications: NotificationConfig,
    pub(super) statement: StatementSettings,
}

impl SessionMeta {
    pub(super) fn overlay_notifications(
        &self,
        fields: &[Pack],
        index: usize,
        base: &NotificationConfig,
    ) -> Result<NotificationConfig, String> {
        if !self.dialect.speaks_5x() {
            return Ok(base.clone());
        }
        NotificationConfig::parse(fields, index, self.dialect)
            .map_err(|parse_failure| metadata_notifications_failure(&parse_failure))
            .map(|statement| NotificationConfig::overlay(statement, base))
    }

    pub(super) fn begin_settings(&self, fields: &[Pack]) -> Result<TxSettings, String> {
        let statement = crate::fields::statement_settings(fields, 0)?;
        let notifications = self.overlay_notifications(fields, 0, &self.notifications)?;
        Ok(TxSettings {
            notifications,
            statement,
        })
    }
}

pub(super) fn arm_statement(
    conn: &mut Connection,
    statement: StatementSettings,
    policy: &relate_core::deadline::TimeoutPolicy,
) {
    let limit = policy.resolve(statement.timeout);
    conn.set_statement_limit(limit);
    conn.set_access_mode(statement.access_mode);
}
