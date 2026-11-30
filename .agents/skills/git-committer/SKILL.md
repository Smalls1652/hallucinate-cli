---
name: git-committer
description: >
  Generate and apply Conventional Commits for staged Git changes. Use whenever the user wants to commit staged changes, generate a commit message, or finalize a commit. Trigger on phrases like "commit this", "generate a commit message", "what should I commit", "write a commit message for these changes", "squash and commit", or any request to create or finalize a Git commit. Always use the Conventional Commits format (type: description) — never generate plain commit messages.
license: MIT
metadata:
  author: "Tim Small"
  version: "2.0.0"
---

# Git Committer

Generate and apply Conventional Commits for staged Git changes.

## Conventional Commits Format

All commit messages MUST follow the [Conventional Commits 1.0.0](https://www.conventionalcommits.org/) specification:

```
<type>[optional scope]: <description>

[optional body]

[optional footer(s)]
```

### Types

Choose the type that best describes the commit:

| Type | When to use | SemVer |
|------|-------------|--------|
| `feat` | A new feature | minor |
| `fix` | A bug fix | patch |
| `docs` | Documentation only changes | patch |
| `style` | Code style changes (formatting, semicolons, etc. — no code change) | patch |
| `refactor` | A code change that neither fixes a bug nor adds a feature | patch |
| `perf` | A code change that improves performance | patch |
| `test` | Adding missing tests or correcting existing tests | patch |
| `build` | Changes that affect build system, dependencies, or project builds | patch |
| `ci` | Changes to CI configuration files and scripts | none |
| `chore` | Other changes that don't modify src or test files | none |

If you're unsure between types, ask yourself: "Is this a new capability users notice?" → `feat`. "Is this repairing something broken?" → `fix`. "Is this internal housekeeping?" → `chore` or `refactor`.

### Scope (optional)

Add a scope in parentheses after the type to indicate which part of the codebase is affected:

```
feat(parser): add array parsing support
fix(api): handle null responses
```

Use a short noun describing the section: `api`, `parser`, `auth`, `config`, `ui`, `cli`, etc. Omit the scope if the change is broad or touches many areas.

### Breaking changes

Indicate breaking changes in **one** of two ways:

1. **Exclamation mark** after type/scope: `feat!: drop Node 6 support` or `feat(api)!: change signature`
2. **Footer**: Include `BREAKING CHANGE: <description>` in the footer

You can use both for maximum visibility, but one is sufficient.

### Description

A short summary of the code change, immediately after the colon and space. Keep it concise (under 100 characters is ideal). Use imperative, present tense: "add" not "added" or "adds". Do not capitalize the first letter. Do not put a period at the end.

### Body (optional)

A longer description providing additional context. Start one blank line after the description. Use this to explain **why** the change was made and what the implications are. Separate paragraphs with a blank line. The body is free-form — write it naturally.

### Footers (optional)

One or more footers one blank line after the body (or after the description if there's no body). Common patterns:

- `Closes #123` — references a GitHub issue
- `Refs: abc123` — references a commit SHA
- `BREAKING CHANGE: description` — documents the breaking change
- `Signed-off-by: Name <email>` — for DCO-signed commits
- `Rough-in for #456` — work-in-progress references

Footer format: `<token>: <value>` or `<token> #<value>`.

## Workflow

### Step 1: Check for staged changes

Run `git diff --cached` to see what's currently staged.

**If the output is empty or null**, immediately stop and tell the user: "Nothing has been staged yet. Stage your changes first with `git add <files>` and then ask me to generate a commit message."

### Step 2: Analyze the diff

Carefully read the diff output. Focus on:

- What actually changed (additions, deletions, modifications)
- The **purpose** of the changes — what problem do they solve or what capability do they add?
- Which part(s) of the codebase are affected (for scope)
- Whether the changes introduce a breaking API change

### Step 2.5: Ask clarifying questions if ambiguous

Before generating the message, check for ambiguity. **Pause and ask the user** if any of these apply:

- **Type uncertainty** — The change could reasonably be `feat` vs `refactor`, `fix` vs `perf`, etc. Ask which best captures the intent.
- **Scope uncertainty** — The change touches multiple areas and it's unclear which scope (or whether to omit one).
- **Breaking change uncertainty** — It's unclear whether a change is breaking from the consumer's perspective. Ask the user.
- **Multiple unrelated changes** — The diff contains distinct, unrelated changes. Suggest splitting into separate commits with individual messages.
- **Missing context** — The diff alone doesn't reveal why a change was made or what issue it addresses (e.g., no issue number referenced).

Phrase questions briefly and offer suggestions. Example: "This adds a new caching layer — should this be `feat` (new capability) or `perf` (performance improvement)?" Wait for the user's answer before proceeding.

### Step 3: Generate the commit message

Construct a Conventional Commit message:

1. **Pick the type** — `feat`, `fix`, or another appropriate type from the table above
2. **Add a scope** if the change is clearly limited to one area (e.g., `auth`, `api`, `config`). Skip it for broad changes
3. **Add `!`** if this is a breaking change
4. **Write the description** — short, imperative, lowercase first letter, no period
5. **Add a body** if the change needs context (one blank line after description, then paragraphs)
6. **Add footers** for issue references, breaking changes, etc.

### Step 4: Present the message and loop for approval

Show the generated commit message in a plaintext Markdown codeblock. Ask the user: "Does this look right? Reply with comments to revise, or say 'commit' / 'go ahead' / 'ok' to apply it."

Then enter a **revision loop**:

1. **If the user provides feedback or requested changes** — revise the commit message accordingly and present the updated version. Go back to step 4a.
2. **If the user says "commit", "go ahead", "ok", "looks good", or similar approval** — proceed to Step 5.
3. **If the user says "skip", "never mind", or "cancel"** — stop without committing.

Do not apply the commit until the user explicitly approves. If the user is unsure, suggest alternatives.

### Step 5: Apply the commit

Once the user has approved, apply the commit:

```bash
git commit -F - <<EOF
<type>[scope]!: <description>

<body if any>

<footer if any>
EOF
```

Then confirm to the user: "Committed as `<short type>: <first few words of description>`."

## Examples

### Simple feature

```
feat(auth): add JWT token refresh
```

### Bug fix with scope

```
fix(parser): handle empty input gracefully
```

### Feature with body

```
feat(api): add user profile endpoint

Add GET /api/users/:id/profile to return user
profile data including preferences and activity.

Closes #42
```

### Breaking change with exclamation

```
refactor!: drop support for Node 14
```

### Breaking change with footer

```
feat(config): support extended config files

Config objects can now extend other config files
using the `extends` key.

BREAKING CHANGE: `extends` key is now used for
extending other config files instead of storing
theme data.
```

### Documentation update

```
docs: correct spelling of CHANGELOG
```

### Multiple footers

```
fix: prevent racing of requests

Introduce a request id and a reference to latest
request. Dismiss incoming responses other than from
latest request.

Remove timeouts which were used to mitigate the
racing issue but are obsolete now.

Reviewed-by: Z
Refs: #123
```

### Chore

```
chore(deps): update dependency pytest to v8
```
