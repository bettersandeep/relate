### Notes

- The nightly open churn peak RSS gate now re-executes itself under `MIMALLOC_PURGE_DELAY=0` and holds the pinned run to 1.6x the held state on Linux x86_64 (down from 2.0x; every other host stays at 2.0x), instead of judging mimalloc's wall-clock purge race; the default-delay run is reported, never judged (ADR-1088).
