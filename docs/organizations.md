# Organizations and access

## Organizations

Every repository belongs to an organization, at `oak.space/<organization>/<repo>`. An organization is known only by its lowercase name, the same one in its URLs and clone paths. Every account comes with a personal organization named after its username, which has exactly one member. To work with others, create an organization from your home page (or `POST /api/orgs`) and invite them.

Storage is counted per organization, as the sum of its repositories. Each repository stores its own content, so the same file in two of them counts in both. See [limits](limits.md).

## Members and roles

| Role | Can |
|---|---|
| **Owner** | Everything, including deleting the organization. |
| **Admin** | Manage members, groups and what they can reach, the organization's agents, and settings. Full access to every repo. |
| **Member** | Create repos in the organization, which they can then read and write, and read or write the repos they've been given access to. |

The organization's people are its built-in `members` group, managed under People in Settings → Groups, where owners and admins add people, change roles and remove them, and anyone can leave. From the terminal, `oak group add members alice` and `oak group remove members alice`. Removing someone also takes away their groups and what they were given on its repositories. Path rules that name them (`@alice`) stay, so take them out of those too. Only an owner can add, change or remove an owner. Owners and admins can always read and write every repository, and change any [path rule](path-permissions.md).

## Who can see a repository

A repository can be read by:

- the organization's owners and admins, who can always read and write it,
- the [groups](groups.md) given Read or Write on it, and everyone in them,
- someone added to that one repository on their own, for an outside collaborator, and
- everyone, when the built-in `public` group has Read (a public repository).

Being in the organization doesn't on its own give access to its private repositories; the built-in `members` group has to be given access first. A member who creates a repository gets Write on it. Only people with Write can push branches or merge, unless the repository takes external contributions.

All of this is in the repository's Settings → Access, with the switch between public and private and the [path rules](path-permissions.md) below it. From the terminal, `oak group grant web mono --role write` gives a group access and `oak group grant public mono` makes a repository public; `oak group revoke` undoes either. `PATCH /api/{owner}/{name}/visibility` also switches between public and private.

Inside a repo, [path rules](path-permissions.md) can narrow access to particular folders, or publish parts of a private repo to everyone.

## External contributions

Owners and admins can let people without write access contribute, like a pull request from a fork. Turn on External contributions in the repository's Settings → General. It's off by default.

With it on, anyone who can read the repo (for a public repo, any signed-in person or agent) can clone it and push a branch of their own:

```bash
oak clone acme/widgets
cd widgets
oak switch -c fix-typo-in-readme
# ...edit...
oak desc "Fix a typo in the README"
oak commit --push
```

Their branch shows on the Branches page marked External, with who opened it, and the branch API reports `"external": {"author": "<username>"}`. Then:

- Only its author and the repo's writers can push to an external branch. A contributor can't push to `main`, to a writer's branch, or to another contributor's branch, and has to push under a new branch name instead.
- A contributor can hold up to 20 open branches in a repo, and can close (withdraw) their own. Merging, renaming, reopening and everything else stays with writers.
- Turning the setting off keeps existing external branches, but their authors can't push to them until it's turned back on.

## Moving and renaming

- **Transfer a repository** to another organization from its Settings (or `POST /api/{owner}/{name}/transfer`). Its history, branches and settings come along; the old organization's grants don't, so the new owners grant access again. A public repository stays public.
- **Rename a repository** from its Settings.
- **Rename an organization** from its Settings → General. Addresses with the old name stop working, so update remotes and links. The old name isn't kept for you: someone else can take it.

## Restoring a repository

A deleted repository is kept for 30 days. Until then, owners and admins can bring it back from the organization's Settings → Deleted, under its old name or another one. Its branches, history, access and settings come back with it; its Pages sites don't. Deleting an organization is immediate and can't be restored.

To put `main` back to an earlier commit, use the repository's Settings → Danger → Restore main. It makes a new commit with the files as they were, so the history in between stays and it can be undone the same way. Open branches, marks and settings aren't changed. While git leads `main`, or on an archived repository, it's refused.

## Archiving a repository

Owners and admins can archive a repository from its Settings → Danger (or `POST /api/{owner}/{name}/archive`). An archived repository is read-only: pushes, merges, branch changes and settings changes are refused, while it stays readable and clonable. Unarchive it from the same place (or `POST /api/{owner}/{name}/unarchive`). An archived repository can still be transferred or deleted.

## Audit log

Owners and admins can read who did what (membership changes, merges, settings changes) in the organization's Settings → Audit log, or at `GET /api/orgs/{slug}/audit`. Entries are kept. The IP address and user agent on an entry are cleared after 180 days.

## The organization page

`oak.space/<org>` lists the organization's repositories that the visitor can see. Settings → General chooses whether people outside the organization can see the page.
