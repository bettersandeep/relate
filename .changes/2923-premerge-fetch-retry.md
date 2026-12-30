### Notes

- `scripts/premerge-check.sh` tries the base-branch fetch up to three times before reporting it, because a sibling process fetching the same new commit into the clone can leave the commit visible before its tree and blobs are all written, and this fetch's connectivity check then fails with `bad object refs/premerge/base-<pid>` for a ref it did not make. The concurrency case of `test_premerge_check_cli.sh` flaked on that once in CI; two new cases pin the retry (two failures retried to the verdict) and the bound (three attempts, last error reported).
