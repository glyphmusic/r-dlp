# Releases

In the Glyph workspace, read [PUBLISH.md](../PUBLISH.md) before releasing or deploying. Start independent tasks together and use CI for routine tests.

# Pull requests

Before opening a pull request, read https://docs.glyph.my/contributing/pull-requests
(Markdown: https://docs.glyph.my/contributing/pull-requests.md) and follow it:
one issue per pull request, the description template in
`.github/pull_request_template.md`, a `## Unreleased` changelog entry, the
wording check, and a last line `Agent: <model slug> via <tool>`.

# Writing

- Never write an em dash (the long dash, U+2014) anywhere: UI text, translations, docs, changelogs, release notes, comments and commit messages. Use a colon, a comma, a period or parentheses instead (`AUTH: Sign-in`, not `AUTH` + em dash + `Sign-in`). Not an en dash or `--` either.
