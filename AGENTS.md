# Coding style

* Keep comments minimal.
If the code is obvious it doesn't need a comment explaining it.
Comments should be for why you're doing something out of the ordinary or something
that is not obvious.
Or for code that is particularly hard to read or complex.

# .gitignore

Add any files created intermediately (e.g. `.db` files, build artifacts) to `.gitignore`. Prefer glob patterns when possible.

# Task context

New tasks/features are tracked in Linear (team "Preston Garrison", project "chlorophyll").
Check there for the originating issue before starting work not otherwise scoped in chat.
Post the implementation plan as a comment (or the description) on the relevant issue before
or as you start coding, and move it to "In Progress".
If you do work that isn't already tracked as an issue, create one for it (even retroactively),
so Linear stays a complete record of what's been done and why.
