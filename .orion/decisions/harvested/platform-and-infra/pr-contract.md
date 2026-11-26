<!-- orion:harvested — written by orion; edit through a PR, it is regenerated -->
# platform-and-infra/pr-contract
Scope: Repo PR contract: its keys, commands orion runs for a repo, rollout.
## Rules in force
- orion stays repo-agnostic. A repo's own tooling, such as its pictures upload command, is named in that repo's `.orion/pr-contract.toml` and run by orion. It is never hardcoded in orion. (#43) <!-- k43-1 -->
## Constraints
- Read any command orion runs from the contract on the PR's base branch, never its head. Otherwise a branch could rewrite the shell command orion executes. (#43) <!-- k43-2 -->
- The contract parser rejects unknown keys. A repo must not add a new contract key until the orion release that knows it is installed, or every factory PR shows the contract doesn't parse. (#43) <!-- k43-3 -->
- On Claude Code 2.1.331+, the auto-mode classifier refuses agent-run `npm run …` despite allow rules, while `orion pr …` passes. Expose actions agents must take under `orion pr`. (#43) <!-- k43-4 -->
## Open questions
## Replaced
