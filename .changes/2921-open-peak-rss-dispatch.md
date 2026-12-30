### Notes

- The shared Linux peak-RSS sampler (`process_peak_rss_bytes`) now reads the process's own `VmHWM` instead of `getrusage` `ru_maxrss`, which carries the launcher's high-water across `exec` (about 300 MB under `cargo test` on CI) and put a floor of roughly 1.6x under the open churn peak RSS gate's ratio. A test spawns a child of a parent holding 256 MiB and requires the child's reading to be small.
- The manual `Background cadences` run gains `only: open-peak-rss`, which runs the open churn peak RSS gate alone (minutes), so its linux/x86_64 distribution can be measured on CI by dispatching it repeatedly. The verification-gates row records the 25-run distribution (1.767 to 2.139 against the 2.0 bound; nothing retained after a reopen).
