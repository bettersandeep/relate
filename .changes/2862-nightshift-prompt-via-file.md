### Notes

- The stellar night-shift workflow builds its model prompt in a file under `RUNNER_TEMP` instead of `$GITHUB_ENV`, blanks the runner file commands for the model step, and carries the review lanes' deny policy verbatim; a test plants a `PROMPT_EOF` line in a card and checks no environment write results (REL8-4616).
