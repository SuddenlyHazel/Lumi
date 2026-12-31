# Working on Lumi

## Product description

A self-hostable app builder for anyone who has a server. This could be a familiy inside a home lab or or a team running it at work. Use everyday language in setup and navigation.

## Development data

Lumi 0.1.0 has only development projects. When the project format changes, update the fixtures with it and skip migrations for earlier development builds. Keep recovery for interrupted edits. Ask before deleting local data unless the user has already authorized a reset.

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
