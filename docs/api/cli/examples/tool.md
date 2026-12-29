# Example: ontology tools on the CLI (`relate tool`)

Discover and run Ontology Graph Spec 2.0.0 tools (`CANONICAL_READ_QUERY` and
`CANONICAL_WRITE_QUERY`) directly from the CLI against any store carrying an
ontology. Requires the `ontology-tools` preview feature (`--preview
ontology-tools`, `RELATE_PREVIEW=ontology-tools`, or `preview:
[ontology-tools]` in `relate.yaml`).

```bash
# List every read-only tool in a store as JSON
relate tool list -d ./mydata --read-only --preview ontology-tools --json

# Search tools by name, title, description, entity alias, or parameter name
relate tool search "engineer" -d ./mydata --read-only --preview ontology-tools --limit 5 --toon

# Run a read tool with --param
relate tool run Person__find_by_name -d ./mydata --read-only --preview ontology-tools \
  --param name=Ada --json

# Run a write tool with a JSON object (and override one key with --param)
relate tool run Person__create_person -d ./mydata --preview ontology-tools \
  --args '{"name":"Linus","age":20}' --param age=55 --json

# Pipe JSON arguments on stdin with --args -
printf '{"name":"Linus"}\n' | \
  relate tool run Person__find_by_name -d ./mydata --read-only --preview ontology-tools \
    --args - --mode envelope

# Cap output rows and bound execution time
relate tool run list_all_people -d ./mydata --read-only --preview ontology-tools \
  --max-rows 10 --timeout 5s
```

When a markdown vault commits `relate.yaml` with `preview: [ontology-tools]`
beside `ontology.yaml`, no `--preview` flag is needed and `--read-only` opens
an unbootstrapped vault with zero disk mutations:

```bash
relate tool list -d ./my-vault --read-only
relate tool run Person__find_by_name -d ./my-vault --read-only --param name=Ada
```

The [CLI integration test](../../../../surfaces/relate-cli/tests/integration/e2e_tool.rs)
exercises preview gating, discovery filters, `--param` / `--args` / stdin
merging, closed JSON Schema rejections, `--read-only` hiding/refusal,
plan-time read/write gate enforcement, `--max-rows`, `--timeout`, and
unbootstrapped markdown vaults in CI.
