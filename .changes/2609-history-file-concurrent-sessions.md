### Fixed

- The interactive shell's history file is now only appended to during a session and compacted at exit only when it has grown past twice its bound (2000 lines), so statements recorded by another shell open on the same history file are no longer lost when a session exits (ADR-1034).
