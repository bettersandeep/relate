---
type: adr
area: infra
claim: af29dc9747cb0bb93367232dd3a8a9b37977befe
date: 2026-12-21
deciders: the maintainers
name: 0998-the-release-pushes-to-main-with-a-deploy-key
status: proposed
tags:
  - ci
  - security
  - release
title: The release pushes its version commits to main with a deploy key, never the workflow token
---

# ADR-0998: The release pushes its version commits to main with a deploy key, never the workflow token

## Context

A ruleset that requires the `CI gate` check on `main` rejects every push without a green check, except for its bypass actors. `release.yml` pushes three commits straight to `main` (the version bump, the Swift package stamp, the advance past the tag), each with the workflow token. The Actions app cannot be a bypass actor, so once the ruleset is enforced the release can no longer cut.

## Decision

The three jobs that push to `main` check out and push with a write deploy key, held as the secret `RELEASE_PUSH_KEY` in the environment `release-push` (deployment branches limited to `main`). The ruleset names the `DeployKey` actor type as a bypass actor. Each job declares the environment and fails at once if the secret is empty: there is no fallback to the workflow token, which would pass while the ruleset only evaluates and fail after it is enforced. The jobs drop to `contents: read`; the key, not the token, writes.

A bypass for the `DeployKey` type matches any deploy key with write access, so the repository must carry exactly one, `release-push`; the repository-policy check declares it and reports any other as drift (ADR-0997). The key is created and rotated by the repository owner.

A canary workflow proves the mechanism on a branch with the same ruleset shape (`refs/heads/release-push-canary`: a required check that never reports, the deploy key as bypass): weekly, on dispatch and on pushes to `main` that touch the release workflow, never on a pull request. The key's push must succeed and the same push with the workflow token must be rejected by a repository rule, so a ruleset that stopped enforcing fails the canary instead of passing it.

## Consequences

- The release keeps working when the ruleset is enforced, and nothing else can push to `main` without the check except repository administrators.
- A leaked `RELEASE_PUSH_KEY` can push to `main` unreviewed. Mitigations: the environment is limited to `main`, the policy check keeps the key count at one, rotation is one owner step.
- The key must exist before the release workflow runs; until then the release fails at the guard, before it changes anything.

## Alternatives

A GitHub App installation token as an `Integration` bypass actor names exactly one actor and is short-lived, at the cost of creating and installing an app; this ADR can be superseded by that choice with the same workflow shape. A personal access token ties the release to a person. Keeping the Actions app as the pusher is not possible: it cannot bypass a ruleset.
