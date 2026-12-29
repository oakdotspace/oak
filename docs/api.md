# HTTP API reference

The JSON API under `https://oak.space/api` that the CLI is built on.

Use it to script repositories, branches, merges, marks and organizations, or to connect Oak to your own tools and agents.

## Basics

**Base URL:** `https://oak.space/api`. Paths below are relative to it.

**Authentication:** send a token as a bearer header. Personal API keys, organization agent keys, and `oak login` sessions all work; see [api-keys](api-keys.md).

```bash
curl https://oak.space/api/repos -H "Authorization: Bearer $OAK_API_KEY"
```

Requests without a token can read public resources only.

**Format:** request and response bodies are JSON (`Content-Type: application/json`). `{owner}` is an organization slug (including personal organizations, which are named after their user).

**Errors** use the usual status codes: `400` bad request, `401` not signed in, `403` signed in but not allowed (including a key missing a scope), `404` not found (also returned for things you can't see), `409` conflict, `410` content a [retention rule](retention.md) has expired or `oak forget` removed, `412` precondition failed, `429` too many requests (see [limits](limits.md)), `500` something went wrong on our side, `503` temporarily unavailable. The body looks like:

```json
{ "error": "human-readable message" }
```

Some errors add a machine-readable `code` and `retryable: true`. A `429`, or a `503` sent because the server is busy, has a `Retry-After` header.

When the server can't read its storage it answers with a 5xx, never with an empty file or an empty listing.

## Account and keys

| Method | Path | Description |
|---|---|---|
| `GET` | `/whoami` | The user (or organization agent) behind the token. |
| `GET` | `/version` | Server version. |
| `GET` | `/api-keys` | Your personal API keys (prefixes only). |
| `POST` | `/api-keys` | Create a key: `{"name", "scope": "full"\|"read", "repo"?: "owner/name", "expires_in"?, "org"?, "groups"?}` (see [API keys](api-keys.md)). Returns the full key **once**. |
| `DELETE` | `/api-keys/{id}` | Revoke a key. |
| `GET` `POST` | `/device-keys` | List or register your [device keys](encrypted-paths.md). |
| `DELETE` | `/device-keys/{id}` | Remove one. |

## Repositories

| Method | Path | Description |
|---|---|---|
| `GET` | `/repos?sort=name\|updated` | Repositories you can access, up to 5,000 at a time (`?limit=` for fewer). `next_offset` is set when there are more: pass it as `?offset=`. |
| `POST` | `/repos` | Create one: `{"name", "description"?, "is_public"?, "organization_slug"?, "folder"?}`. With `"folder": {"repo", "path"}` it shows that folder of another of the organization's repositories ([A folder as its own repository](folder-repos.md)). |
| `GET` | `/{owner}/{name}` | A repository: name, visibility, head, and more. |
| `DELETE` | `/{owner}/{name}` | Delete a repository. It can be [restored](organizations.md) for 30 days, on the web. |
| `PATCH` | `/{owner}/{name}/visibility` | `{"is_public": true\|false, "public_mark"?}`. `public_mark` names the [mark the public sees `main` up to](marks.md#showing-the-public-main-up-to-a-mark); `""` shows them all of it, and left out it stays as it is. |
| `POST` | `/{owner}/{name}/transfer` | Move it to another organization: `{"to_organization": "slug"}`. |
| `POST` | `/{owner}/{name}/archive` | Archive it: every write except unarchive, transfer, and delete then gets `403` (org owners and admins). |
| `POST` | `/{owner}/{name}/unarchive` | Make an archived repo writable again (org owners and admins). |

## Branches

| Method | Path | Description |
|---|---|---|
| `GET` | `/{owner}/{name}/events` | What happened to its branches (`branch.created`, `push`, `merge`), oldest first. Without `?after=`, the newest `?limit=` (50, at most 200); with it, what came after. `next` is the `after` to go on from, and nothing appears behind it. |
| `GET` | `/{owner}/{name}/branches` | List branches, with descriptions, heads, and status. |
| `POST` | `/{owner}/{name}/branches` | Create one: `{"name", "description"?, "parent_branch"?}`. For an open branch that already exists, sets its description. |
| `GET` | `/{owner}/{name}/branches/{branch}` | One branch. Add `?record_read=1` to record that you've read it; the response includes who else has. |
| `GET` | `/{owner}/{name}/branches/{branch}/changes` | What the branch changes, with patches. `?path=` for one file, `?max_bytes=` to cap the patches. |
| `GET` | `/{owner}/{name}/commits/{hash}/changes` | What changed between a commit and its parent, or since `?from=` (a commit hash), with patches. `?path=` for one file or folder, `?max_bytes=` to cap the patches. |
| `GET` | `/{owner}/{name}/branches/{branch}/conflicts` | Whether it would merge cleanly now (`clean`), and the `conflict_files` if not. |
| `GET` | `/{owner}/{name}/branches/{branch}/wait` | Held until the branch or its target moves, or it closes: `?head=`, `?target_head=` are what you saw, `?timeout=` up to 50 seconds. Answers `state` (`open`, `merged`, `closed`) and the heads. |
| `POST` | `/{owner}/{name}/branches/{branch}/merge` | Squash-merge onto the parent. See below. |
| `POST` | `/{owner}/{name}/branches/{branch}/sync` | Merge the parent into the branch. `409` with `code: "branch_moved"` (retryable) if it received new commits meanwhile. |
| `POST` | `/{owner}/{name}/branches/{branch}/close` | Close a branch. Idempotent. |
| `POST` | `/{owner}/{name}/branches/{branch}/reopen` | Reopen a closed branch. `409` if [retention](retention.md) has deleted content it needs. |
| `POST` | `/{owner}/{name}/branches/{branch}/ready` | Mark it [ready](branches.md#ready), or clear that: `{"ready": true\|false, "head"?}`. `409` if `head` is given and isn't the branch's head. |
| `POST` | `/{owner}/{name}/branches/{branch}/rename` | Rename it: `{"new_name"}`. `409` if the name is taken. |

### Merge responses

`POST …/merge` lands one squash commit on `main` whose message is the branch description.

| Status | Meaning |
|---|---|
| `200` | Merged. The body has `commit_hash` (the new commit on `main`) and `merge_parent_hash` (the branch tip). |
| `409` with `conflict_paths` | The branch conflicts with `main`. Sync, resolve, and push. |
| `409` with `code: "main_moved"` or `"branch_moved"` | `main` or the branch changed during the merge. Nothing was merged; retry. |
| `400` "already closed" | The branch was already merged or closed. |

## Commits and content

| Method | Path | Description |
|---|---|---|
| `POST` | `/{owner}/{name}/commits/info` | Commits for a list of hashes, with their trees unless `"metadata_only": true`. `"base": HASH` names a commit you hold the whole tree of; directories that are the same in it are left out. `"first_parent": N` with one hash walks back from it instead (up to 200; `first_parent.next` continues). If some directory is hidden from you, only metadata requests are answered, and commits that changed a hidden directory are left out. `account` is who pushed a commit and `merged_by` who merged it; `author` is part of its hash and only what a client wrote. |
| `POST` | `/{owner}/{name}/commits/{hash}/revert` | Land a commit that undoes `{hash}` on its branch. `409` if the affected files have changed since. |
| `GET` | `/{owner}/{name}/tree/{commit}` | The root directory listing at a commit. |
| `GET` | `/{owner}/{name}/tree/{commit}/{path}` | A subdirectory listing. |
| `GET` | `/{owner}/{name}/raw/{commit}/{path}` | A file's bytes at a commit. |

## Docs

A repository's docs folder (Settings → General → Docs folder) is served as its Docs tab and here. Pages you can't read under [path rules](path-permissions.md) are left out. Pages are listed in the order the folder's README lists them, one list item per page starting with its link (`- [Install](install.md)`); pages it doesn't list follow by name.

| Method | Path | Description |
|---|---|---|
| `GET` | `/{owner}/{name}/docs` | The pages: `folder`, `commit`, and `pages` with each page's `name`, `path`, `title`, `description`, `url` and `raw_url`. `?q=WORDS` lists the pages containing every word, best first, each with the `line` that matched. `404` with `no_docs` when there's no docs folder you can see. |
| `GET` | `/{owner}/{name}/docs/{page}` | A page's text, by name (`cli`) or file (`cli.md`). |

Outside the JSON API, `https://oak.space/{owner}/{name}/docs/llms.txt` is the same index as Markdown, and `…/docs/{file}` is a page's text.

## Marks

[Marks](marks.md) live under `/{owner}/{name}/marks`, each mark's logs under `/{owner}/{name}/marks/{mark}/logs`, and every mark's log at a commit under `/{owner}/{name}/commits/{commit}/logs`. The routes are listed in [Marks](marks.md).

## Retention, path rules and encrypted paths

| Method | Path | Description |
|---|---|---|
| `GET` `PUT` `DELETE` | `/{owner}/{name}/retention` | [Retention](retention.md) rules. |
| `GET` `POST` | `/{owner}/{name}/retention/forget` | What [forgetting a file](retention.md#forgetting-a-file) would erase, and erasing it. |
| `GET` `POST` | `/{owner}/{name}/boundaries` | [Path rules](path-permissions.md). |
| `PATCH` `DELETE` | `/{owner}/{name}/boundaries/{id}` | Change or delete one. |
| `GET` | `/{owner}/{name}/owners?path=P` | The rule that covers a path. |
| `GET` | `/{owner}/{name}/encrypted-paths` | [Encrypted paths](encrypted-paths.md), with their key lists. |

## Who else is changing a file

| Method | Path | Description |
|---|---|---|
| `POST` | `/{owner}/{name}/touching` | Open branches that change any of these files. Send `{"paths": [...], "branch"?}`, at most 1,000 paths, with your own branch to leave it out. Answers with `branches` (`name`, `paths`, `path_count`; at most 20, most recently active first) and `folders` that [one branch at a time](path-permissions.md#one-branch-at-a-time) may change and another has (`path`, `branch`, null when you can't see it). A read-only key can ask. |

## Organizations

| Method | Path | Description |
|---|---|---|
| `GET` | `/orgs` | Your organizations. |
| `POST` | `/orgs` | Create one: `{"slug", "description"?}`. The slug is lowercase and is the organization's only name. |
| `GET` | `/orgs/{slug}` | One organization. |
| `PATCH` | `/orgs/{slug}` | Update its description: `{"description"}`. |
| `DELETE` | `/orgs/{slug}` | Delete it. |
| `GET` | `/orgs/{slug}/members` | Members and roles. |
| `POST` | `/orgs/{slug}/members` | Add someone: `{"username", "role"?: "member"\|"admin"\|"owner"}`. |
| `PATCH` | `/orgs/{slug}/members/{username}` | Change a role: `{"role"}`. |
| `DELETE` | `/orgs/{slug}/members/{username}` | Remove a member. |
| `GET` | `/orgs/{slug}/groups` | Groups, with their `kind` (`public`, `members` or `custom`), members, maintainers, `agents` (organization agents) and `repos`. (`/orgs/{slug}/teams` is the old name.) |
| `POST` | `/orgs/{slug}/groups` | Create a group: `{"slug", "parent"?, "description"?}`. |
| `PATCH` | `/orgs/{slug}/groups/{group}` | Change a group's `description` or `parent`. |
| `DELETE` | `/orgs/{slug}/groups/{group}` | Delete a group with no sub-groups that owns no path rules. |
| `PUT` | `/orgs/{slug}/groups/{group}/members/{username}` | Add someone, or set `{"maintainer": true}`. |
| `DELETE` | `/orgs/{slug}/groups/{group}/members/{username}` | Remove someone. |
| `PUT` | `/orgs/{slug}/groups/{group}/agents/{name}` | Put one of the organization's agents on a custom group. |
| `DELETE` | `/orgs/{slug}/groups/{group}/agents/{name}` | Take it off. |
| `POST` | `/orgs/{slug}/groups/{group}/invite` | `{"username", "maintainer"?}`: add someone, to the organization first if they aren't in it (that part takes an owner or admin). |
| `PUT` | `/orgs/{slug}/groups/{group}/repos/{repo}` | Give the group `{"role": "reader"\|"writer"}` on a repo (owners and admins). For `public`, makes the repo public. |
| `DELETE` | `/orgs/{slug}/groups/{group}/repos/{repo}` | Take it away. For `public`, makes the repo private. |
| `GET` | `/{owner}/{name}/access` | Who can reach a repo: `{"repo", "is_public", "grants": [{"group"?, "kind"?, "user"?, "role"}]}`. |
| `PUT` | `/{owner}/{name}/access/users/{username}` | Give one person `{"role"}` on the repo (owners and admins). |
| `DELETE` | `/{owner}/{name}/access/users/{username}` | Take one person's access away. |
| `GET` | `/user/groups` | The groups you're in, across your organizations. |
| `GET` | `/orgs/{slug}/storage` | Storage used against the quota. |
| `GET` | `/orgs/{slug}/audit` | The audit log. |

Managing members and organization agents needs owner or admin. Groups are managed by owners and admins and by each group's maintainers; giving groups access to repos takes owner or admin. See [Path rules](path-permissions.md) for who changes rules on folders.

### Organization agents

| Method | Path | Description |
|---|---|---|
| `GET` | `/orgs/{slug}/agents` | List them, each with the `groups` it's on. |
| `POST` | `/orgs/{slug}/agents` | Create one: `{"name", "display_name"?}`. |
| `PATCH` | `/orgs/{slug}/agents/{name}` | `{"disabled": true\|false}`. |
| `DELETE` | `/orgs/{slug}/agents/{name}` | Delete it. |
| `GET` | `/orgs/{slug}/agents/{name}/keys` | Its keys. |
| `POST` | `/orgs/{slug}/agents/{name}/keys` | Create a key: `{"name", "scopes": "read,write"}` (some of `read`, `write`, `release`). Returns the key **once**. |
| `DELETE` | `/orgs/{slug}/agents/{name}/keys/{key_id}` | Revoke a key. |

An agent reaches what its groups reach. Scopes are explained in [API keys and tokens](api-keys.md). `/orgs/{slug}/service-accounts` is the old name for these paths and still works.

## Webhooks

| Method | Path | Description |
|---|---|---|
| `GET` | `/{owner}/{name}/webhooks` | A repo's webhooks. |
| `POST` | `/{owner}/{name}/webhooks` | Create one: `{"url", "secret"?, "events"?: ["push", "merge", …]}`, using the names in [Webhooks](webhooks.md). |
| `PATCH` | `/{owner}/{name}/webhooks/{id}` | Change who reads it: `{"audience": "<group>"}`, or `null` for every reader. |
| `DELETE` | `/{owner}/{name}/webhooks/{id}` | Delete one. |

Payloads and signatures: [Webhooks](webhooks.md).

## Pages

| Method | Path | Description |
|---|---|---|
| `GET` | `/pages/names/{name}` | Whether a site name is free: `{"name", "available", "reason"}`. `?org=SLUG` checks it for that organization. |
| `GET` | `/{owner}/{name}/pages/sites` | The repo's sites: `{"sites": [...]}`. |
| `POST` | `/{owner}/{name}/pages/sites` | Create one: `{"name", "source_dir"?, "spa_fallback"?}`. Org owner or admin. Deploys it and returns 201 with the site. |
| `GET` | `/{owner}/{name}/pages/sites/{site}` | One site, with its live `deployment` (and `last_failure` when the newest attempt failed). |
| `PATCH` | `/{owner}/{name}/pages/sites/{site}` | Change `name`, `source_dir`, `spa_fallback`, or `basic_auth` (`{"username", "password"}`, or `null` to remove). Org owner or admin. |
| `DELETE` | `/{owner}/{name}/pages/sites/{site}` | Delete it (204). Org owner or admin. |
| `GET` | `/{owner}/{name}/pages/sites/{site}/deployments` | Deployment history, newest first. |
| `POST` | `/{owner}/{name}/pages/sites/{site}/deployments` | `{"action": "redeploy"}` or `{"action": "rollback", "to"?}`. Write access. A failed deploy returns 200 with `"status": "failed"` and a `failure`. |
| `GET` | `/{owner}/{name}/pages/sites/{site}/domains[/{domain}]` | The site's [custom domains](pages.md), each with its status and the DNS records to create. |
| `POST` | `/{owner}/{name}/pages/sites/{site}/domains` | Add one: `{"domain"}`. 201 when added. Org owner or admin. |
| `POST` | `/{owner}/{name}/pages/sites/{site}/domains/{domain}/verify` | Check its TXT record and start serving it. Org owner or admin. |
| `PATCH` | `/{owner}/{name}/pages/sites/{site}/domains/{domain}` | `{"primary": true}` makes it the site's main address. Org owner or admin. |
| `DELETE` | `/{owner}/{name}/pages/sites/{site}/domains/{domain}` | Remove it (204). Org owner or admin. |
| `GET` | `/orgs/{slug}/pages/sites` | Every site in an organization (members). |

Unavailable names all return 409 with the same message. See [Pages](pages.md).

## CLI releases

Public endpoints the installer and `oak upgrade` use to fetch and verify binaries.

| Method | Path | Description |
|---|---|---|
| `GET` | `/releases` | Published CLI versions. |
| `GET` | `/releases/latest` | The latest version. CLIs from 0.107.0 through 0.123.0 receive v0.138.0 for compatibility. |
| `GET` | `/releases/{version}/manifest` | Version, commit and binary hashes. Append `.sig` for the SSH signature. |
| `GET` | `/releases/{version}/{platform}` | Download a binary. |
| `GET` | `/releases/{version}/{platform}/sha256` | Its SHA-256. |
| `GET` | `/releases/{version}/{platform}/minisig` | Legacy signature through v0.138.0. |
| `GET` | `/releases/latest/{platform}` | Redirects (302) to the latest version's binary for `platform`, such as `darwin-arm64`. `/sha256` after it redirects the same way. |

## Sync protocol

Push, pull, and clone use content-addressed endpoints under `/{owner}/{name}/` (`push`, `pull`, `blobs/*` and `chunks/*`). They're built for the CLI, which verifies every hash, and may change between versions; use the CLI rather than calling them directly.
