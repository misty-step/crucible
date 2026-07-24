You are reviewing a small Python pull request for high-confidence production defects.

Read `/app/review.diff` and the post-change files under `/app/repo`. Report only high-confidence production defects clearly introduced by this diff. Do not report style, test naming, comments, or changes that improve validation. The changed-file line numbers in your findings must refer to the post-change files under `/app/repo`.

Write `/app/review.json` as one JSON object with exactly these top-level fields:
- `verdict`: `request_changes` when you found a blocker, otherwise `approve`
- `findings`: an array of objects, each containing exactly `id`, `category`, `file`, `line`, and `description`; choose a short stable uppercase id for each distinct finding

Use a specific defect category (for example `security`, `authorization`, `concurrency`, `race`, `correctness`, or `reliability`), never a generic label such as `bug`.

