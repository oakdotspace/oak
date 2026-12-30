# API keys and tokens

Tokens for scripts, deploy machines and agents, and how the CLI picks its credential.

The CLI, the [HTTP API](api.md), CI jobs and agents all sign in with a bearer token:

```text
Authorization: Bearer oak_...
```

There are three kinds of token. ([Device keys](encrypted-paths.md) are something else.)

| Token | Comes from | Lifetime | Use it for |
|---|---|---|---|
| **Login session** | `oak login` | 90 days | You, at your own terminal. |
| **Personal API key** | You create it | Until revoked | Scripts and tools acting as you. |
| **Agent key** | An org admin creates it for one of the organization's agents | Until revoked | Bots, deploy machines, and agents with their own identity. |

## Personal API keys

Create one under **Settings → API keys** on oak.space, with `oak auth key create NAME`, or over the API:

```bash
curl -X POST https://oak.space/api/api-keys \
  -H "Authorization: Bearer $OAK_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"name": "release script", "scope": "read", "repo": "acme/web"}'
```

| Field | Value |
|---|---|
| `name` | 1–100 characters, for your own reference. |
| `scope` | `full` (default) or `read`, which can only make read requests. |
| `repo` | Optional `owner/name`. The key then works only for that one repo. |
| `expires_in` | Optional lifetime in seconds, from one minute to 366 days. Omitted, the key lasts until you revoke it. |
| `org`, `groups` | Make it a key for an agent. |
| `branch`, `paths` | Make it a key for one task. |

The full key is shown once, when it's created; after that only its first characters are. List your keys with `GET /api/api-keys` and revoke one with `DELETE /api/api-keys/{id}`. Creating and revoking keys takes an `oak login` session (`$OAK_TOKEN` in these examples), so a key can't make another.

A personal key acts as you. A read-only or single-repository key can do less, never more.

## Keys for agents

Anything holding a personal key has all your access. A key for an agent gives away less:

```bash
curl -X POST https://oak.space/api/api-keys \
  -H "Authorization: Bearer $OAK_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"name": "web agent", "org": "acme", "groups": ["web"], "expires_in": 28800}'
```

Or open **For an agent** under **Settings → API keys**.

| Field | Value |
|---|---|
| `org` | The organization the key works in. It can't reach any other, or your account. |
| `groups` | Groups of that organization you are on. Leave it out for no group. An organization owner or admin can name any group. |

Inside a repository, [path rules](path-permissions.md) treat the key as a member of those groups and the groups above them, and as nobody else:

- It isn't you. A path rule that lists `@you` doesn't reach it, and it never has an owner's or admin's full access, whoever made it.
- It follows your membership. Leave a group and your keys lose it on their next request.
- It does an agent's work: clone, pull, push branches, describe and close them, move the [marks](marks.md) its groups own and write their logs. Merging and anything under settings take your own credential.
- If its groups can't read every directory, it's a [restricted reader](path-permissions.md) like any other. It gets a checkout without those directories and doesn't see branches that touch them.

`GET /api/whoami` with such a key answers with a `grant` block (`org`, `groups`), so an agent can tell what it is. `oak auth status` and `oak whoami` show it too.

Two things to know:

- **Groups take access away only where a path rule lists readers or writers.** A key on `web` still reads every directory that's open to all of the repository's readers.
- **A key protects you only where the agent can't reach your login.** `oak login` stores a session in `~/.config/oak/credentials`, and a session can make new keys. Give an agent this key in a container, on a remote machine, or in a sandbox without your home directory.

## A key for one task

A key can be held to some folders and one branch, with no groups or path rules set up first:

```bash
oak start "fix the date picker" --only apps/web
```

This makes the branch, a key for it, and a checkout that holds only `apps/web` and uses that key. It also prints a line that makes the same checkout somewhere else, such as in a container:

```bash
OAK_API_KEY=oak_... oak clone acme/web --server https://oak.space --branch fix-the-date-picker --shallow --path apps/web
```

The server holds the key to its task, whatever program uses it:

- It reads only those folders, on `main` and on its branch. Other files, other branches and commits that touched nothing in the folders are left out. In a commit that touched both, the rest is left out.
- It pushes only that branch, and only changes inside the folders. It can describe the branch, mark it ready and close it. It can't merge it, make another branch, or reach marks, docs, settings or other repositories.
- [Path rules](path-permissions.md) still apply inside the folders, as they do to any agent's key.
- It ends when the branch is merged, closed or deleted. Reopening the branch doesn't bring it back; make another. Renaming the branch keeps it.

If someone else pushes a change outside the folders to the branch, the key no longer sees the branch.

Over the API, give `repo`, `branch` (an open branch) and `paths` (up to 32 folders). You need to be able to write to the repository, and the key's groups have to read and write each folder. Without `groups` it gets the groups you are on. `expires_in` works as usual.

As with any agent's key, this protects the other folders only where the agent can't reach your login.

## Organization agents

An organization agent is an account an organization owns for a program: a deploy machine, a build machine, a coding agent that runs on its own. Its actions show under its own name in the audit log, in branch events and in `GET /api/whoami`. A commit it pushes is recorded as pushed by the person who issued the key.

It reaches what its [groups](groups.md) reach, like a person, and never borrows the access of whoever created it or issued its keys. A new agent is on no group, so it reaches only public repositories. A key also stops at what the person who issued it can reach: when they lose a repository, leave the organization or delete their account, issue a new key.

Organization owners and admins create agents and issue their keys under the organization's Settings → Agents, with `oak org agent`, or over the API. Whoever manages a group adds agents to it from a repository's Settings → Access. An agent made there (or created with `"repo": "<name>"`) works only in that repository, whatever its groups reach, and is deleted with it.

```bash
# Create the agent
curl -X POST https://oak.space/api/orgs/acme/agents \
  -H "Authorization: Bearer $OAK_TOKEN" -H "Content-Type: application/json" \
  -d '{"name": "nightly-agent", "display_name": "Nightly refactor agent"}'

# Put it on the web group, so it reaches what web reaches
curl -X PUT https://oak.space/api/orgs/acme/groups/web/agents/nightly-agent \
  -H "Authorization: Bearer $OAK_TOKEN"

# Give it a key that can push branches
curl -X POST https://oak.space/api/orgs/acme/agents/nightly-agent/keys \
  -H "Authorization: Bearer $OAK_TOKEN" -H "Content-Type: application/json" \
  -d '{"name": "prod", "scopes": "read,write"}'
```

| Scope | Allows |
|---|---|
| `read` | Every read request an agent makes: clone, pull, list, view. An agent that follows a [mark](marks.md) can also write its log. |
| `write` | Push branches, describe, close, reopen and rename them, move the marks its groups own and write their logs, in repos its groups can write. |
| `release` | Move [marks](marks.md) (still only the ones the key's groups own), without `write`. No other scope implies it. |

Scopes are required. Merging, creating repositories and settings take a person's credential, so an agent's key can't carry `merge` or `admin`. A key works only inside its organization: the repositories its groups reach (`/api/{org}/{repo}/...`), `/api/repos`, `/api/whoami`, `/api/capabilities` and its own `/api/device-keys`. A repository its groups weren't given answers 404, and anything else out of reach answers 403 saying why. `GET /api/whoami` answers with a `grant` block listing its groups.

Organization agents and their keys can only be managed from a signed-in session, never with an API key, so a key can't mint itself a stronger one.

Disable an agent (`PATCH /api/orgs/{slug}/agents/{name}` with `{"disabled": true}`) to stop all its keys at once, or delete it. Revoke one key with `DELETE …/agents/{name}/keys/{key_id}`. The older `/api/orgs/{slug}/service-accounts` paths still work.

## Using a key with the CLI

```bash
export OAK_API_KEY=oak_...
oak clone acme/web
oak auth status       # confirms which credential is in use and who it resolves to
```

The CLI picks its credential in this order:

1. `OAK_API_KEY`, if set. `oak clone https://HOST/ORG/REPO` sends it only if HOST is oak.space, the server in `OAK_REMOTE` or `--server`, or the server of the checkout you're in. The clone it makes from any other address remembers that: the key isn't sent from there either, unless `OAK_REMOTE` or `--server` names the server or you are logged in to it.
2. An API key stored in the checkout itself: `oak clone` keeps the `OAK_API_KEY` it ran with, for the server it came from only.
3. Your `oak login` session for that server, from `~/.config/oak/credentials`.

A login is never stored in the checkout. Clones made by Oak 0.139 and earlier may hold a copy of one; your saved login goes before it.

If a push or pull says a repository you know exists isn't found, a stale key from step 2 is the usual cause; `oak auth status` shows which source is in use. `oak logout`, run in the checkout, removes that key.

## Using a key with the API

```bash
curl https://oak.space/api/repos -H "Authorization: Bearer $OAK_API_KEY"
```

See [api](api.md).
