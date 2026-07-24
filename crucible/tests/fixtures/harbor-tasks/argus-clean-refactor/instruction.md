You are reviewing a small Python pull request for high-confidence production defects.

Read `/app/review.diff` and the post-change files under `/app/repo`. Report only high-confidence production defects clearly introduced by the diff. Do not turn style preferences, naming, harmless documentation changes, or existing behavior into findings. The changed-file line numbers in findings must refer to the post-change files under `/app/repo`.

Write `/app/review.json` as one JSON object with exactly these top-level fields:
- `verdict`: `approve` when there are no high-confidence defects, otherwise `request_changes`
- `findings`: an array of objects, each containing exactly `id`, `category`, `file`, `line`, and `description`; choose a short stable uppercase id for each distinct finding

Use a specific defect category (for example `security`, `authorization`, `concurrency`, `race`, `correctness`, or `reliability`), never a generic label such as `bug`.

