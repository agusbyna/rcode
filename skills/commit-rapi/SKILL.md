---
name: commit-rapi
description: Use when asked to commit changes. Writes a conventional commit message from the actual diff and verifies tests pass first.
---

# Commit rapi

When the user asks to commit:

1. Run `git status --short` and `git diff --stat` with the bash tool.
   Read the diff of any file you did not change yourself in this session;
   do not commit changes you cannot explain.
2. Run the project's test command (for rcode: `cargo test --locked`).
   If tests fail, stop and report; do not commit.
3. Stage only the files that belong to the change. Leave unrelated
   untracked files (scratch files, generated output) out.
4. Message format: `type: short summary` where type is one of
   feat, fix, docs, refactor, test, chore. Summary in imperative mood,
   under 72 characters, no trailing period. Add a body only when the
   why is not obvious from the summary; wrap it at 72 characters.
5. After committing, show `git log --oneline -1` and confirm the working
   tree state. Never push unless the user asked for it.
