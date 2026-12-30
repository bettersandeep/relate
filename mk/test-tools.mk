# Script-test targets that live outside the Makefile (included from it; the
# Makefile is past the 1000-line split bound). Annotated and phony like every
# target (the Makefile's ANNOTATED reads mk/*.mk beside it); a member of test-scripts,
# listed on the Makefile's test-scripts line.

## test-ci-tool-scripts: Unit-test the ELF alignment check, the CI timings report, the loadtest environment model, the mutation lane's judge, the pre-merge test filter, the dev-tools table reader and drift scan, the Dependabot draft predicate, the Jepsen workflows' control and pin, and the sonic cache sync
test-ci-tool-scripts:
	$(PYTHON) $(CURDIR)/scripts/tests/test_check_elf_alignment.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_ci_timings_report.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_loadtest_env.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_mutation_lane.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_premerge_test_filter.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_dev_tools.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_ci_draft_predicate.py
	$(PYTHON) $(CURDIR)/scripts/tests/test_jepsen_workflows.py
	bash $(CURDIR)/scripts/tests/test_sonic_cache_sync.sh

## test-clippy-all-features: Seeded proof of the all-features lint gate (ADR-0963): scripts/clippy-all-features.sh over a scratch one-crate workspace goes red on a lint behind a non-default feature and green without it (skips without cargo clippy unless RELATE_REQUIRE_TOOLS=1, which the CI lint-features stage sets)
test-clippy-all-features:
	sh $(CURDIR)/scripts/tests/test_clippy_all_features_seeded.sh

## test-clippy-wasm32: Seeded proof of the wasm32 lint gate (ADR-0988): the wasm stage's own clippy command from .sonic/ci.yml over a scratch workspace goes red on a wasm32-only lint and green without it (skips without the wasm32 target unless RELATE_REQUIRE_TOOLS=1, which the CI wasm stage sets)
test-clippy-wasm32:
	sh $(CURDIR)/scripts/tests/test_clippy_wasm32_seeded.sh
