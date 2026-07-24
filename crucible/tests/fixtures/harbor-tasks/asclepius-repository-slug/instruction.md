Repair the small repository after this review finding:

> The preparation boundary must canonicalize GitHub owner/repository casing before the enrollment lookup. Preserve enrollment rules: the supplied enrollment set is an exact allowlist and must not itself be rewritten.

Update only `repository.py`. `prepare_repository` must return a lowercase `owner/name` slug, use that prepared slug for the existing exact-membership check, and keep its validation behavior. The verifier exercises mixed-case enrolled and non-enrolled repositories plus a mixed-case allowlist entry that must remain non-enrolled.
