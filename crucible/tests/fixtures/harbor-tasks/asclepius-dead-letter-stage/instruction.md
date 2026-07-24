Repair the small queue worker after this review finding:

> Dead-letter retry must fail closed for retired and unknown stages. Only active scheduled stages may retry; a denylist lets new or misspelled stages retry by accident.

Update only `dead_letter.py`. Keep the existing active-stage policy and make `should_retry_dead_letter` allow only known active stages. Retired stages and arbitrary future/unknown values must return false. The verifier checks both active stages and several retired or unknown values.
