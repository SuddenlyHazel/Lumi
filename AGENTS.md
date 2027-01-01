# Working on Lumi

## Product description

A self-hostable app builder for anyone who has a server. This could be a familiy inside a home lab or or a team running it at work. Use everyday language in setup and navigation.

## Development data

Lumi 0.1.0 has only development projects. When the project format changes, update the fixtures with it and skip migrations for earlier development builds. Keep recovery for interrupted edits. Ask before deleting local data unless the user has already authorized a reset.

## Git workflow

### Branches

- Never commit directly to `main`.
- Start new work on a branch from an up-to-date `main`. Reuse the current branch for related work. Create a separate branch for unrelated work.
- Use a prefix from the table below followed by a short, lowercase, hyphen-separated name, such as `fix/streaming-responses`.

| Prefix | Purpose |
| --- | --- |
| `feat/` | New functionality |
| `fix/` | Bug fixes |
| `refactor/` | Internal restructuring |
| `cleanup/` | Simplification and dependency cleanup |
| `docs/` | Documentation and diagrams |
| `chore/` | Tooling, maintenance and infrastructure |
| `test/` | Test coverage |

### Commits

- Commit completed, independently meaningful changes locally as you work. No additional permission is needed for local commits.
- Separate unrelated changes. Include relevant tests, documentation and lockfile updates with the implementation.
- Run the relevant checks and review the staged diff before each commit.
- Keep unrelated user changes, generated artifacts and secrets out of commits.
- Avoid temporary, checkpoint and work-in-progress commits.

### Commit messages

Follow [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/). The scope and body are optional.

```text
<type>(<scope>): <description>

<body explaining why>
```

- Use the imperative mood and describe the specific change. Avoid vague subjects like `fix bugs` or `update files`.
- Keep the entire subject under 72 characters. Start the description with a lowercase letter unless it begins with a proper noun. Omit trailing punctuation.
- Use the body to explain motivation and significant trade-offs when useful.

```text
fix(gateway): preserve responses split across stream boundaries
refactor(auth): replace manual cookie parsing with the cookie crate
refactor(storage): derive SQLite row mappings
docs: diagram the VM lifecycle and recovery paths
docs(apps): document runtime and publishing constraints
```

### Remote operations

- Push only when the user explicitly requests it.
- Require explicit user authorization before force-pushing, rewriting published history, deleting branches or merging a pull request.
- When the user confirms a branch has been merged, switch to `main` and fast-forward it from the remote.

### Multiple agents

- The coordinating agent manages branches, reviews and verifies the combined changes, and creates the commits.
- Subagents work within their assigned files and leave changes uncommitted unless explicitly instructed otherwise.

## Optional plan and goal workflow

Use the workflow below only when the user explicitly asks you to propose a plan. For other requests, proceed directly with the authorized work and verify the result. Skip the proposal, plan file and goal-setting step unless requested.

All paths below are relative to the Lumi repository root.

1. **Propose a plan.** Write a Markdown file in `./plans/` with a descriptive filename. Include the intended outcome, scope, steps, acceptance criteria and verification checks. Record the **requested model thinking level** and briefly explain why it fits the work.

   Present every proposal **in chat** with all three items below, then stop.

   - **Requested model thinking level** — State the level you recommend for execution and give a brief reason.
   - **Plan overview** — Summarize the outcome, main changes and how you will verify success. Give enough detail for the user to evaluate the proposal without opening the file.
   - **Full plan** — Link to the Markdown file in `./plans/`.
2. **Request feedback and a review on the plan**
3. **Wait for the user to say to set a goal.** Revise the proposal as requested. Only when the user explicitly asks you to set a goal for that plan, set the goal using the agreed outcome and acceptance criteria. Link the goal to the plan.
4. **Execute the plan.** Once the goal is set, proceed without another approval step. Track progress and verification results in the plan. Keep it in `./plans/` while the goal is active, paused or blocked.
5. **Archive after completion.** Verify the acceptance criteria and record the results. Once the goal is marked complete, move the plan to `./plans/executed/` under the same filename. Create the directory if needed. Preserve the plan's history and never overwrite an earlier plan.
