### Fixed

- The interactive shell's history file is no longer rewritten from a session's own list at exit, so shells open at the same time keep each other's entries; entries are appended as they are entered and the file is compacted at exit only once it holds more than 2000 lines (ADR-1034).
