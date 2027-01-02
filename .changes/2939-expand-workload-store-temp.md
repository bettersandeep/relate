### Notes

- The nightly expanded-workload job builds the Stack Overflow store and its report under the runner's temp directory instead of `target/`, so a restored rust-cache can no longer hand the builder a hollow `so.db` (directories without files) that the engine refuses as an ambiguous legacy store.
