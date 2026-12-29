### Notes

- The Bolt concurrency CI leg kills a case that blocks past 180 s and reports it by name, instead of holding the job silent until the action timeout (the 2026-12-28 hourly hang). The leg's failure line says it is a hang to investigate, never a limit to raise. The root cause of that one hang is not found: the suite runs in about 2 s locally and did not hang in 360 runs under load.
