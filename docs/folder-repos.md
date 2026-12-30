# A folder as its own repository

Giving one folder of a repository its own name, readers and history, without copying it.

Say `acme/company` holds everything, and `libs/ui` in it is something other people should be able to use and work on. Make a repository that shows that folder:

```bash
oak repo create acme/ui --folder company:libs/ui --public
```

`acme/ui` is now a repository like any other to whoever uses it:

```bash
oak clone acme/ui        # libs/ui is the top folder; nothing else is there
cd ui
oak switch -c new-button
oak commit
oak push
oak merge
```

There is one set of files and one `main`. A merge in `acme/ui` is a commit on `main` of `acme/company`, under `libs/ui`, by whoever merged it. A change to `libs/ui` made in `acme/company` is in `acme/ui` as soon as it lands. Nothing is copied, and nothing has to be kept in step.

## What it shows

- **History:** the commits on `main` that changed the folder. One that also changed something else shows only its part in the folder, without its description.
- **Branches:** the open branches that change only the folder. A branch pushed to `acme/ui` is also a branch of `acme/company`, where you can review and merge it with everything around it.
- **Nothing else:** other folders, their file names, and the commits and branches that touch them aren't in clones, on the web or in the API, not even for the organization's owners. They can use `acme/company`.

## Who can use it

The new repository has its own visibility, groups and people, in its Settings → Access. They are separate from the other repository's:

- Someone who can read `acme/ui` can read the folder, whether or not they can read `acme/company`.
- Someone who can write to `acme/ui` can push branches and merge them into the folder on `main`.
- With [external contributions](branches.md) on, readers can push branches, and writers merge them.

[Path rules](path-permissions.md) on the folder, inside it or around it still apply to everyone.

If `acme/company` shows the public its `main` only [up to a mark](marks.md#showing-the-public-main-up-to-a-mark), the public sees `acme/ui` up to that mark too. People given access to either repository see all of the folder.

Making one takes an owner or admin of the organization, since it opens the folder to the new repository's readers. That includes the folder's past: anything that was ever in it on `main` is in the new repository's history. Deleting it takes away the name and leaves the folder and its history where they are.

## Limits

- The folder has to be on `main` already, and in a repository of the same organization.
- Marks, webhooks, Pages, retention, GitHub sync and path rules are set in the repository the folder is in.
- It can't be transferred, and a commit is reverted in the repository the folder is in.
- On the web it has its README, its files and its settings. Branches and commits are on the pages of the repository the folder is in.
- There are no partial checkouts of it (`oak clone --path`).
- A [key for one task](api-keys.md#a-key-for-one-task) is made in the repository the folder is in.
- A folder with an [encrypted path](encrypted-paths.md) in or around it, or with a path rule that hides part of its history, can't be one.
