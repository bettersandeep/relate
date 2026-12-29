//! Re-exports of the canonical host OS/arch vocabulary owned by
//! `relate_feedback::report`, shared by the release channel (macOS and Linux)
//! and agent-feedback reports (also Windows).

pub(crate) use relate_feedback::report::{arch_word, os_word};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tables_name_the_supported_hosts_and_refuse_the_rest() {
        assert_eq!(os_word("linux"), Some("linux"));
        assert_eq!(os_word("macos"), Some("darwin"));
        assert_eq!(os_word("windows"), Some("windows"));
        assert_eq!(os_word("freebsd"), None);
        assert_eq!(arch_word("aarch64"), Some("arm64"));
        assert_eq!(arch_word("x86_64"), Some("amd64"));
        assert_eq!(arch_word("riscv64"), None);
    }
}
