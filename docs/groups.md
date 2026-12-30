# Groups

A group is a named list of an organization's people, such as `eng` or `billing`. Access to repositories is given to groups, and [path rules](path-permissions.md) name groups as the owners, readers and writers of folders. The organization's own [agents](api-keys.md) can be on groups too.

A repository's Settings → Access lists every group and person that can reach it, with one box to add another by name, or to make a group and give it access in one step. A group's name opens its page, where you add and remove its people and agents. A group belongs to the organization, so a change made from one repository applies wherever the group has access. The organization's Settings → Groups lists every group with its counts and the repositories it reaches, and is where you set the members of a group that reaches no repository yet. From the terminal it's `oak group`, and over the API `/api/orgs/{slug}/groups` ([api](api.md)).

A personal account has groups too, managed the same way. It has only one member, so its groups can't take other people; they're where the account's agents get access. To let someone else into a repository on a personal account, give them a grant of their own on its Access.

## Built-in groups

Every organization has two groups it can't delete:

| Group | Who's in it |
|---|---|
| `public` | Anyone, signed in or not. Giving it Read on a repo makes the repo public. It can't be given Write. |
| `members` | Everyone in the organization. Adding someone to `members` adds them to the organization, and removing them takes them out of it and every group. |

Their members follow from the organization, so neither can be nested or take agents. Nobody is added to any other group automatically.

## Creating groups and adding people

Run these in a checkout, or add `--org ORG`.

```bash
oak group create web --description "Web app"
oak group add web alice
oak group add web bob --maintainer
oak group invite web carol      # adds carol to the organization first if needed
oak group list                  # every group, as a tree
oak group show web              # parent, maintainers, members, repos
oak groups                      # the groups you're in
```

Organization owners and admins manage every group. A group's **maintainers** manage it and every group under it: they add and remove members, appoint maintainers and create sub-groups. Adding a maintainer again keeps them one; to make them a plain member, remove them first. Inviting someone who isn't in the organization yet takes an owner or admin. Anyone can leave the organization (`oak group remove members alice`), which takes them out of every group; leaving one group takes a maintainer of it.

## Nested groups

A group can sit under another: `oak group create billing --parent eng`. Someone in `billing` counts as a member of `eng` too, so anything given to `eng` reaches everyone in `billing`. Maintainers go the other way: a maintainer of `eng` also maintains `billing`.

A top-level group takes an owner or admin to create; a sub-group takes a maintainer of the group above it. A name that a [path rule](path-permissions.md) already uses, such as a deleted group's, takes an owner or admin again.

## Giving a group access to a repo

Give a group **Read** or **Write** on a repo, and everyone in it (and in its sub-groups) gets that:

```bash
oak group grant web acme/site --role write
oak group revoke web acme/site
oak group grant public site     # make the repo public
```

The same grants are in the repository's Settings → Access. Granting access takes an organization owner or admin, who can always read and write every repository. See [organizations](organizations.md).

## Folders

Inside a repository, [path rules](path-permissions.md) narrow access to folders by group: a rule's owner group can always read and write there, and its other readers and writers can be `@group/name`. Rules are edited in Settings → Access, under the grants, or with `oak access`.

## Agents on groups

An organization's [agents](api-keys.md) are its own accounts for programs, created under Settings → Agents or with `oak org agent create`. An agent reaches what its groups reach, never its creator's access. A new agent is on no group, so it reaches only public repositories.

```bash
oak group agent list            # each agent and its groups (owners and admins)
oak group agent add web deploy-bot
oak group agent remove web deploy-bot
```

Adding an agent takes a maintainer of the group, or an owner or admin. A repository's Settings → Access can also make an agent that works only in that repository, whatever its groups reach. A person can also give an agent a [key that works as some of their groups](api-keys.md) without making an organization agent.
