---
name: changelog-entry
description: Create a changelog entry with `changie new`, including the non-interactive form and how to leave an optional field empty. Use whenever a change needs a changelog entry. Never write changelog YAML by hand.
---

# Changelog entry

- Never create or write changelog YAML files by hand. Always use `changie new` to generate entries.
- Run it from the repository root:

  ```bash
  changie new --kind "<kind>" --body "<description>" \
    --custom "project=<project>" --custom "issue=<number>" --custom "author=<handle>" \
    --interactive=false
  ```

- `issue` and `author` are optional. For an empty optional field:
  - if you run locally with a user, ask the user for the value; or
  - pass a space (for example `--custom "issue= "`), then edit the generated file and replace `' '` with `""`.
- The kinds and the custom fields the repository accepts are in `.changie.yaml` at the repository root.

## Enforcement

CI fails a pull request that needs a changelog entry and has none.
