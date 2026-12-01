<!-- orion:harvested — written by orion; edit through a PR, it is regenerated -->
# platform-and-infra/pr-contract
Scope: Repo PR contract: its keys, commands orion runs for a repo, rollout.
## Rules in force
- orion stays repo-agnostic. A repo's own tooling, such as its pictures upload command, is named in that repo's `.orion/pr-contract.toml` and run by orion. It is never hardcoded in orion. (#43) <!-- k43-1 -->
## Constraints
## Open questions
## Replaced
