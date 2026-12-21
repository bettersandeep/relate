---
type: adr
area: infra
claim: 0fc70c841dbf8958847c0a057605b6df4026c7ea
date: 2026-12-21
deciders: the maintainers
name: 0997-repository-settings-are-checked-against-a-declared-policy
status: accepted
tags:
  - ci
  - security
title: Repository protection settings are declared in a file and checked nightly for drift
---

# ADR-0997: Repository protection settings are declared in a file and checked nightly for drift

## Context

The repository's protection lives in settings no pull request can see or review: the rules on `main`, the Actions token default, the allowed-actions policy. They drifted without anyone noticing: `main` has a ruleset that blocks deletion and force-push but names no required status check and no pull-request rule, so the CI gate decides nothing at merge time. A setting that is only ever read in a web page cannot be reviewed, diffed or alerted on.

## Decision

`.github/repo-policy.json` declares the settings the repository relies on: the default branch's rules (required check `CI gate`, pull request required, deletion and force-push blocked) and the workflow token default (`read`). `scripts/repo_policy.py` reads the live settings through the REST API and reports each item as `OK`, `DRIFT` (readable and different) or `UNREADABLE` (the token may not read it, or the call failed). A nightly workflow runs it and keeps one issue, `Repository policy drift`, current: opened or updated on a finding, closed on a clean run. The run fails on drift (exit 1) or on unreadable settings (exit 2); unknown is never a pass.

The rules of `main` come from the ruleset endpoints, which the default workflow token can read on a public repository. Classic branch protection and the Actions permissions need Administration: read, which a workflow token cannot be granted; they are read with an owner-provided token (`REPO_POLICY_TOKEN`) and are `UNREADABLE` until it exists.

The policy also names the write deploy keys the repository may have (by title), because a ruleset can name the `DeployKey` actor type as a bypass: any write deploy key bypasses it, so an extra one is an unreviewed way around the rules. A rule that is declared active but lives in an `evaluate` ruleset is reported as drift ("declared active, live evaluate"), with what the ruleset would have done to the last day's pushes as context, so the owner can see the effect of switching it on before doing it.

The policy declares only what the owner has decided. `can_approve_pull_request_reviews` and `allowed_actions` are left out: the first is the same setting that lets `GITHUB_TOKEN` open pull requests, which three workflows do; the second is already covered by the SHA-pinning ratchet on workflow files.

## Consequences

- A settings change is a reviewed diff to one file, and a change made in the web UI shows up the next night.
- Today the check reports drift (no required check, no pull-request rule on `main`); that is the point, and fixing it is the owner's setting change.
- Until `REPO_POLICY_TOKEN` is provided the run is red for the unreadable items. That is deliberate: a green run would claim a setting nobody read.
- Not a PR gate, since a PR cannot change what it reads.

## Alternatives

A third-party scanner (Allstar, Scorecard, Legitify): more rules than we want to own, an app install, and policy outside the repository. Reading the settings in a PR job: a PR cannot change them, so a per-PR check adds cost and no information.
