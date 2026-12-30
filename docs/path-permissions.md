# Path rules

Rules on folders: who owns, reads and writes them, and publishing a folder of a private repository.

[Groups](groups.md) decide who can see a repository at all. Inside a repository, path rules decide who reads and writes each folder or file. A private repository can also publish a folder to everyone, or give one [its own repository name](folder-repos.md). To hold back a public repository's newest commits rather than a folder, [show the public `main` up to a mark](marks.md#showing-the-public-main-up-to-a-mark).

Path rules live on the server, in the repository's Settings → Access: a row per rule (its readers, writers and owner group). **Edit** opens a rule in place, and **Add rule** makes one. Organization owners and admins change them there; a group's maintainers can also change the rules their group owns with `oak` or the API. A change takes effect on the next request and is recorded in the organization's audit log. Nothing about them is in the repository's files, so a branch can't change the rules that apply to it.

## Rules

A rule (also called a boundary) is a path in one repository, a directory or a single file, with:

| Setting | Means |
|---|---|
| **Owner group** | The group that owns the path. It can always read and write it, as far as the rules above let it. |
| **Readers** | Who can read the path. Blank means everyone who can read the repo. The owner group and the writers can read it too. |
| **Writers** | Who can change it. Blank means everyone who can read it. |
| **Branches** | How many open branches can change it at once: any number, or one at a time. |

Readers and writers are lists of:

| Principal | Means |
|---|---|
| `@alice` | The user `alice`. |
| `@group/ops` | Everyone in the organization's `ops` group, or in a group under it. (`@team/ops` means the same.) |
| `@group/members` | Everyone in the organization. |
| `*` | Everyone who can already read the repo. |
| `@public` | Everyone, including people with no access to the repo at all. As a writer it opens reading too. |
| *(an empty list)* | Nobody besides the owner group, and organization owners and admins. In Settings → Access, write `none`. |

Organization owners and admins always have full access. A repository with no rules has no restrictions.

On the web, the Files tab says so where a rule applies. A folder or file with a rule has it at the end of its line: `restricted` when the rule limits who can read it, `public` when it opens the path to everyone, and the owner group. The line over an open file names the rules that cover it and their readers. Entries without a rule of their own say nothing, and follow the folder they are in. Group names and readers are shown to members of the organization.

## Nested rules

A path belongs to its deepest rule.

- **Ownership** comes from that rule alone.
- **Access only narrows going down.** You can read a path only if every rule above it lets you. A nested rule can close its path further, but can't reopen what an enclosing rule closed.
- `@public` is the exception: a rule that names it opens its path to everyone, whatever encloses it. Only organization owners and admins can set it.
- The same goes for any other change that lets people who aren't signed in read a folder they couldn't before: in a public repository, or a folder that a public [folder repository](folder-repos.md) shows, going back to the default readers, deleting the rule, or showing hidden history takes an organization owner or admin.

A rule on a directory covers it and everything in it. A rule on a file covers just that file: one on `config/prod.yaml` doesn't cover `config/prod.yaml.bak`. Rules are exact paths, not patterns; `*.pem` or `secrets/**` is refused.

A rule can also be [encrypted](encrypted-paths.md): its files are encrypted before they leave your machine.

## One branch at a time

Some files can't be merged, such as art or models. A rule can let only one open branch at a time change its path:

```bash
oak access add art --owner art-team --one-branch   # a new rule
oak access set art --one-branch                    # a rule that's already there
oak access set art --any-branches                  # any number again
```

In Settings → Access, it's **Branches** when you edit the rule.

The first branch pushed with a change there has the whole folder. Pushing or merging another branch that changes it is refused, and the refusal names the branch that has it, or says "another branch" if you can't see that one. Nothing has to be unlocked: the folder is free again once that branch is merged or closed, or no longer changes it.

- It counts pushed work. Two people can edit the same file on their own machines, and the second to push finds out then. `oak status` says so earlier, once the first has pushed.
- It applies to everyone, owners and admins included. To let another branch through, close the one that has the folder, or change the rule.
- A branch from before the rule was set takes the folder on its next push that changes it, or when it merges.
- A branch from an outside contributor, someone without write access to the repository, doesn't take the folder by being pushed, only when it merges.
- Changes that arrive on `main` from GitHub sync aren't held back.

## Who can change rules

| To | You need to be |
|---|---|
| Change a rule's settings, readers and writers | A maintainer of its owner group, or of a group above it |
| Add a rule inside one you control | The same. It can go to that group or any group under it |
| Give a rule to a group outside that tree | Also a maintainer of the receiving group |
| Delete a rule | A maintainer of the group that owns the rule around it, or of a group above it. With no rule around it, an organization owner or admin |
| Add a rule where none covers the path | An organization owner or admin |
| Open a path to `@public`, or otherwise to everyone | An organization owner or admin |

So the maintainers of `eng` can split `apps/` among eng's sub-groups, and each sub-group's maintainers can split their own directory further.

Changing rules also takes write access to the repository.

## Restricted paths

For someone who can read the repository, a path no rule restricts is readable, and rules take access away. To someone without access to a path:

- **Clones are partial.** `oak clone`, `oak pull` and `oak log --remote` leave out the directories you can't read, not even naming them (see below).
- **The web pages and [Pages](pages.md) sites** leave them out.
- **Writes are refused.** A push, upload or revert that changes a path you may not write is rejected. Merging `main` into your branch is fine; carrying restricted files along unchanged isn't a write.
- **Branches are hidden.** A branch that changes a directory you can't read is hidden from you, since its description could say what's there.
- If the same content is also at a path you can read, you can read it there.

### If you can't read some directories

A commit's hash covers its message, author and files, so a commit can't be served with part of it removed. When a directory is hidden from you, Oak serves `main` as a view: the same commits rebuilt without the directories you can't read. A commit that also changed one of them keeps its author and date, but its message reads "(also changes paths outside your view)". A file renamed out of a hidden directory reads as added, and one renamed into it as deleted. The History tab names such a commit by the files you can read (`docs/install.md, cli/src/diff.rs and 4 more`) instead of its message, and its page lists those files without a description. Neither shows the branch it came from. A commit that changed only hidden directories doesn't appear.

The CLI does this for you:

- `oak clone ORG/REPO` sees that some directories are hidden and clones the rest. `oak sparse` lists what you have, and `--path DIR` still clones only what you name.
- In a full checkout made before a directory was restricted, `oak pull` turns it into a partial one and then pulls. Commit and push your work first; until then `oak pull` stops and says so.
- `oak log --remote` reads `main`'s history through the same view.

Organization owners and admins, and anyone who can read every directory, get the full repository.

Older CLIs get a 403 with `"code": "view_required"` that asks them to upgrade or clone with `--path`. `GET /api/{owner}/{repo}/boundaries` reports `view_required` for scripts; send the view with `?view_protocol=view_v1&view=%2B` (the whole repository) or the `oak-view-*` headers.

## Hidden history

A rule's readers apply to every commit, past ones included, so opening a folder normally opens its whole history. To open it only from now on, change the readers with the history kept hidden:

```bash
oak access set server --read @public --history from-now
```

Every commit up to `main`'s head keeps the readers the rule had until then; the new readers see the commits that come after. This holds back readers only: the rule's writers and its owner group read every commit, so adding a writer or changing the owner group opens the old ones to them. In Settings → Access, edit the rule and pick **Old readers keep everything so far** under History as you change Read.

History is a list of spans, each with its own readers. A commit in a span is read by that span's readers, not the rule's, and the first span it falls in counts. Each end of a span is a commit on `main`, a date (`YYYY-MM-DD`, UTC, the whole day) or an RFC 3339 time, and an end left out is open:

```bash
oak access set server --history-span "2026-01-01..2026-03-31 @group/core" --history-span "..a1b2c3d4 @group/core"
oak access set server --history shown   # remove the spans
```

A commit on `main` is placed by where it is on `main`. A commit on a branch is also placed by when it was made and by the commits on `main` it was built on, and when those disagree, it is read only by people every span would allow, so a doubt hides rather than shows. A rule takes at most 8 spans, and a repository's rules at most 64 combinations of them.

What it covers: file views, trees, raw files and diffs at a commit, content asked for by hash, clones and pulls, History and commit pages, and branches. A diff is read by both of its commits' readers. A branch whose base and head fall on different sides of a span's end is judged by both. Things to know:

- **A rule with spans can't be deleted.** With no rule, nothing would hide the old commits. Removing the spans first (`--history shown`) opens the old commits to the rule's readers.
- **Branches made before the cutoff stay hidden.** A commit on a branch is read by people who could read every commit on `main` it was built on, so the new readers don't see the folder on a branch made before the cutoff, even one that has since pulled `main`. They see it once it's merged.
- **Partial clones of old commits.** When a folder is hidden from you before a cutoff and readable after, your clone's commits gain the folder at the cutoff, and a branch based on a commit from before it can't be pushed through that clone: start a new branch from `main`.
- An encrypted path's history can't have spans, and GitHub sync sends each commit as every reader of the repository may see it.

## Publishing paths with @public

`@public` works the other way, for people with no access to the repository: for them a path is hidden unless a rule grants it to `@public`, even if another rule still names them or their group. That's how a private repository can hold an open-source directory. Forgetting a rule publishes too little, never too much.

Outsiders can read a published directory on the web (the file tree and the files) and on its Docs tab if it is the docs folder. Branches, commits and diffs stay private. A private repository with public paths isn't listed anywhere; people reach it by link.

## API

| Request | Does |
|---|---|
| `GET /api/{owner}/{repo}/boundaries` | The rules whose paths you can read, plus `view_required` and `hidden_directories`. Signed out, `owner_group` is empty and `readers` and `writers` keep only `*` and `@public`: no group or person is named |
| `POST /api/{owner}/{repo}/boundaries` | Add one: `{"path", "owner_group", "readers"?, "writers"?, "one_branch"?}` |
| `PATCH /api/{owner}/{repo}/boundaries/{id}` | Change one; `readers`/`writers` take `null` for the default. `one_branch` takes `true` or `false`. `history` takes `"from_now"`, or a list of `{"from"?, "to"?, "readers"?}` spans (`[]` removes them; `readers` left out keeps the rule's readers before the change) |
| `DELETE /api/{owner}/{repo}/boundaries/{id}` | Delete one. 409 `has_history` while it has spans |
| `GET /api/{owner}/{repo}/owners?path=P` | The rule that owns `P`, told the same way |
| `GET /api/orgs/{org}/groups` | Every group, with members and maintainers |
| `POST /api/orgs/{org}/groups` | Create one: `{"slug", "parent"?, "description"?}` |
| `PATCH /api/orgs/{org}/groups/{group}` | Change its description or parent |
| `DELETE /api/orgs/{org}/groups/{group}` | Delete one with no sub-groups and no rules |
| `PUT /api/orgs/{org}/groups/{group}/members/{user}` | Add someone, or change `{"maintainer": true}` |
| `DELETE /api/orgs/{org}/groups/{group}/members/{user}` | Remove someone |

From the CLI: `oak access`, `oak owners PATH`, and `oak group` ([groups](groups.md)).
