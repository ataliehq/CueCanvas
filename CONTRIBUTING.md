# Contributing to CueCanvas

We use trunk-based development. `main` is the only integration branch.
Start each change from the latest `main` and open a pull request back to it.
Do not stack work on `develop`.

## Make one small change

```sh
git fetch origin
git switch -c fix/preview-refresh origin/main
```

Keep the branch short-lived. Aim to merge the same day. Split larger features
into independently testable changes and keep unfinished behaviour disabled.
For changes to live output, explain how Preview stays separate from Program
and test the relevant failure or recovery path.

## Check and merge

1. Run the tests for the changed behaviour. Use the Git flake from the
   repository root. Never use an unfiltered local path flake.
2. Push the branch and open a PR against `main`. Include the reason, how to
   verify the change and any remaining limitations. Use a draft while work
   is incomplete.
3. Check the latest revision. Resolve review feedback and wait for all
   applicable CI jobs, including the security audit. If another merge changes
   the same code, update the branch and rerun the affected checks.
4. Squash and merge once ready, then delete the merged topic branch. Start
   the next change from the updated `origin/main`.

If a change breaks `main`, prioritise a fix or revert it promptly via PR.
