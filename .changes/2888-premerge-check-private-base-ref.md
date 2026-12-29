### Notes

- `scripts/premerge-check.sh` fetches its base branch into a private ref of the run instead of `refs/remotes/origin/<branch>`, so a concurrent fetch on the same clone (a watcher, a worker in another worktree) no longer fails it with "cannot lock ref".
