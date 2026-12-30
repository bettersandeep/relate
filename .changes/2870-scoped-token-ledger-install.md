### Notes

- The thread-local token ledger install is now scoped to a closure
  (`with_installed_ledger`, ADR-1082) instead of a guard value, so safe code
  can no longer leave the slot pointing at a freed ledger. Breaking for
  `relate-core` users: `relate_core::tokens::LedgerGuard` is removed. No
  surface (C ABI, Python, CLI, Bolt, HTTP, MCP) exposes it.
