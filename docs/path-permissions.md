# Path rules

Rules on folders: who owns, reads, writes and approves them, and publishing a folder of a private repository.

[Groups](groups.md) decide who can see a repository at all. Inside a repository, path rules decide who reads and writes each folder or file, and whose approval a change there needs. A private repository can also publish a folder to everyone.

Path rules live on the server, in the repository's Settings → Access: a row per rule (owner group, readers, writers, approval, self-approve), edited in place, and a last row to add one. Organization owners and admins change them there; a group's maintainers can also change the rules their group owns with `oak` or the API. A change takes effect on the next request and is recorded in the organization's audit log. Nothing about them is in the repository's files, so a branch can't change the rules that apply to it.

## Rules

A rule (also called a boundary) is a path in one repository, a directory or a single file, with:

| Setting | Means |
|---|---|
| **Owner group** | The group that owns the path. It can always read and write it, as far as the rules above let it. |
| **Approval** | `required`: a change needs the owner group's approval before it merges. `advisory`: the branch shows the approval is wanted, but it doesn't block. `off`: neither. |
| **Owners may approve their own branches** | Off by default. |
| **Readers** | Who can read the path. Blank means everyone who can read the repo. |
| **Writers** | Who can change it. Blank means everyone who can read it. |

Readers and writers are lists of:

| Principal | Means |
|---|---|
| `@alice` | The user `alice`. |
| `@group/ops` | Everyone in the organization's `ops` group, or in a group under it. (`@team/ops` means the same.) |
| `@group/members` | Everyone in the organization. |
| `*` | Everyone who can already read the repo. |
| `@public` | Everyone, including people with no access to the repo at all. |
| *(an empty list)* | Organization owners and admins only. |

Organization owners and admins always have full access. A repository with no rules has no restrictions, and nothing waits for an approval.

## Nested rules

A path belongs to its deepest rule.

- **Ownership and approval** come from that rule alone.
- **Access only narrows going down.** You can read a path only if every rule above it lets you. A nested rule can close its path further, but can't reopen what an enclosing rule closed.
- `@public` is the exception: a rule that names it opens its path to everyone, whatever encloses it. Only organization owners and admins can set it.

A rule on a directory covers it and everything in it. A rule on a file covers just that file: one on `config/prod.yaml` doesn't cover `config/prod.yaml.bak`. Rules are exact paths, not patterns; `*.pem` or `secrets/**` is refused.

A rule can also be [encrypted](encrypted-paths.md): its files are encrypted before they leave your machine.

## Who can change rules

| To | You need to be |
|---|---|
| Change a rule's settings, readers and writers, or delete it | A maintainer of its owner group, or of a group above it |
| Add a rule inside one you control | The same. It can go to that group or any group under it |
| Give a rule to a group outside that tree | Also a maintainer of the receiving group |
| Add a rule where none covers the path | An organization owner or admin |
| Open a path to `@public` | An organization owner or admin |

So the maintainers of `eng` can split `apps/` among eng's sub-groups, and each sub-group's maintainers can split their own directory further.

Changing rules also takes write access to the repository. Changing a rule's owner group or approval setting clears the approvals branches already had for it.

## Approvals

The rules a branch touches are the deepest rule of each file it changes. Each `required` one needs an approval from someone on its owner group who didn't work on the branch before the branch can merge. An approval lasts as long as that rule's part of the change stays the same; editing elsewhere, or merging `main` in, keeps it.

Approve on the branch's page, or with `oak approve` and an API key that has the Review scope. `oak approve --path apps/web` approves one rule, and `oak owners --branch` shows what a branch needs.

Organization owners and admins can merge past missing approvals, as the repository's Forcing past approvals setting (Settings → Access) allows.

## Restricted paths

For someone who can read the repository, a path no rule restricts is readable, and rules take access away. To someone without access to a path:

- **Clones are partial.** `oak clone`, `oak pull` and `oak log --remote` leave out the directories you can't read, not even naming them (see below).
- **The web pages and [Pages](pages.md) sites** leave them out.
- **Writes are refused.** A push, upload or revert that changes a path you may not write is rejected. Merging `main` into your branch is fine; carrying restricted files along unchanged isn't a write.
- **Branches are hidden.** A branch that changes a directory you can't read is hidden from you, since its description could say what's there.
- If the same content is also at a path you can read, you can read it there.

### If you can't read some directories

A commit's hash covers its message, author and files, so a commit can't be served with part of it removed. When a directory is hidden from you, Oak serves `main` as a view: the same commits rebuilt without the directories you can't read. A commit that also changed one of them keeps its author and date, but its message reads "(also changes paths outside your view)". A file renamed out of a hidden directory reads as added, and one renamed into it as deleted. The History tab and the commit's page show such a commit the same way, without the branch it came from. A commit that changed only hidden directories doesn't appear.

The CLI does this for you:

- `oak clone ORG/REPO` sees that some directories are hidden and clones the rest. `oak sparse` lists what you have, and `--path DIR` still clones only what you name.
- In a full checkout made before a directory was restricted, `oak pull` turns it into a partial one and then pulls. Commit and push your work first; until then `oak pull` stops and says so.
- `oak log --remote` reads `main`'s history through the same view.

Organization owners and admins, and anyone who can read every directory, get the full repository.

Older CLIs get a 403 with `"code": "view_required"` that asks them to upgrade or clone with `--path`. `GET /api/{owner}/{repo}/boundaries` reports `view_required` for scripts; send the view with `?view_protocol=view_v1&view=%2B` (the whole repository) or the `oak-view-*` headers.

## Publishing paths with @public

`@public` works the other way, for people with no access to the repository: for them a path is hidden unless a rule grants it to `@public`. That's how a private repository can hold an open-source directory. Forgetting a rule publishes too little, never too much.

Outsiders can read a published directory on the web (the file tree and the files) and on its Docs tab if it is the docs folder. Branches, commits and diffs stay private. A private repository with public paths isn't listed anywhere; people reach it by link.

## API

| Request | Does |
|---|---|
| `GET /api/{owner}/{repo}/boundaries` | The rules whose paths you can read, plus `view_required` and `hidden_directories` |
| `POST /api/{owner}/{repo}/boundaries` | Add one: `{"path", "owner_group", "approval"?, "self_approve"?, "readers"?, "writers"?}` |
| `PATCH /api/{owner}/{repo}/boundaries/{id}` | Change one; `readers`/`writers` take `null` for the default |
| `DELETE /api/{owner}/{repo}/boundaries/{id}` | Delete one |
| `GET /api/{owner}/{repo}/owners?path=P` | The rule that owns `P` |
| `GET /api/orgs/{org}/groups` | Every group, with members and maintainers |
| `POST /api/orgs/{org}/groups` | Create one: `{"slug", "parent"?, "description"?}` |
| `PATCH /api/orgs/{org}/groups/{group}` | Change its description or parent |
| `DELETE /api/orgs/{org}/groups/{group}` | Delete one with no sub-groups and no rules |
| `PUT /api/orgs/{org}/groups/{group}/members/{user}` | Add someone, or change `{"maintainer": true}` |
| `DELETE /api/orgs/{org}/groups/{group}/members/{user}` | Remove someone |

From the CLI: `oak access`, `oak owners PATH`, and `oak group` ([groups](groups.md)).
