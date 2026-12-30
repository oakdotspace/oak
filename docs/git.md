# Git

Work on a GitHub repository with Oak, import a git history into Oak, export an Oak history back to git, or keep a repository in step with one on GitHub. All but the last run in the `oak` CLI on your machine and need `git` on your `PATH`. Syncing with GitHub runs on the server.

| You want to… | Use |
|---|---|
| Work on a GitHub repo with `oak`, without an Oak account | `oak clone <git-url>`, then `oak push` |
| Bring a Git repo over from its URL | `oak clone <git-url>` |
| Convert a Git checkout you already have | `oak init --import-git` |
| Bring over a large repository without a local Oak copy | `oak import` |
| Start a repo from a folder in the browser | Upload a folder |
| Get the history back out as Git | `oak export` |
| Keep a repository in step with GitHub | Settings → GitHub |

## Work on a GitHub repository

You can use `oak` on a repository that lives on GitHub, with nothing on oak.space and no Oak account. It uses your own `git` login, and [`gh`](https://cli.github.com) for pull requests.

```bash
oak clone github.com/acme/web
cd web
oak start "Fix the login redirect"   # or: oak switch -c fix-login
# work in the folder it names
oak finish                           # commit, push, open the pull request
```

- `oak push` sends the branch to a GitHub branch of the same name and opens a pull request. The title is the first line of the branch's description and the body is the rest. Pushing again adds to the same pull request, and updates its text if you changed the description.
- Each push is one git commit by your git identity, however many Oak commits it holds.
- `oak finish` keeps the folder `oak start` made, for the changes a review asks for: make them there and run `oak finish` again. Once the pull request is merged, run `oak pull` there, then `oak worktree remove` it from the first checkout.
- Once the pull request is merged or closed, pushing the same work again says so and doesn't open another.
- `oak pull` brings in new commits from GitHub's default branch and merges them into yours. `oak fetch` only updates `main`.
- Merge on GitHub. `oak merge` says so and does nothing.
- Without `gh`, or when it isn't signed in, `oak push` prints the link that opens the pull request. On other git hosts it only pushes the branch, and `oak finish` removes the folder unless you pass `--keep-worktree`.
- To push to a fork, set git's own `remote.pushDefault`: `gh repo fork --remote --remote-name fork`, then `git config remote.pushDefault fork`.
- `oak push` never replaces commits on the GitHub branch that your branch doesn't have, unless you pass `--force`. `oak pull` doesn't bring in commits others add to your branch there.
- Submodules and other files Oak [leaves out](#whats-preserved) stay as they are in what you push. If git changes a file as it stores it (line endings, Git LFS), Oak keeps your version, and the two can conflict once the pull request is merged.

Publishing the clone with `oak push --repo ORG/REPO` makes it an Oak repository, and `oak push` and `oak pull` go there from then on.

## Sync with GitHub

Open the repository's **Settings → GitHub**, name a GitHub repository as `owner/name`, and say where `main` is made:

- **GitHub:** `main` follows GitHub's default branch. Merging a branch in Oak merges its pull request there, so GitHub's checks and branch rules apply. An empty Oak repository is filled with the GitHub history by the first sync. Changes made straight on Oak's `main`, such as an upload, are refused.
- **Oak:** merges happen in Oak, and `main` is sent to the GitHub branch. Commits pushed straight to that branch on GitHub stop the sync, which says so; move them to a pull request.

A sync runs when you push, when GitHub reports a push or a pull request, and now and then. The page shows when the last one was, what went wrong if it failed, any branches it left alone, and paths it left out.

To connect a repository:

- You're an owner or admin of the Oak organization, and an admin of the GitHub repository. Link your GitHub account to Oak first, so GitHub can confirm that.
- Oak's GitHub App is installed on the GitHub repository. The page links to it.
- Both repositories are public, or both are private.
- If a [path rule](path-permissions.md) keeps a folder from some readers, Oak makes `main` (see [Hidden folders](#hidden-folders)).

Syncs act as the person who connected it. If they stop being an admin on either side, syncs stop and say so until another admin connects it again. You can change where `main` is made once the two are in step. **Disconnect** stops syncing and leaves both repositories as they are.

Oak keeps no GitHub token. Each sync uses one that reaches that repository only and lasts an hour.

### Commits on main

Each Oak commit on `main` is one commit on GitHub and the other way round. The ids are the ones `oak export` and `oak import` give, so a GitHub repository you imported earlier is taken up as it is. Neither side is rewritten: if the two have different histories, the sync stops and changes nothing.

Encrypted paths aren't sent. A file over 100 MiB (104857600 bytes) on `main` stops the sync. On a branch it blocks that branch while others can still sync. Settings shows **Blocked** and the reason until the branch syncs or closes. A new branch with no changes does not count as blocked. What an import leaves out (see [What's preserved](#whats-preserved)) is left out of Oak here too.

### Branches as pull requests

- Every open Oak branch becomes the GitHub branch `oak/<name>` with a pull request. The pull request's title is the first line of the branch's description and its body is the rest. A branch with no changes yet waits, and so does one from someone who can't write to the repository.
- A branch goes as the files at its head: one commit holding its changes against the commit on `main` it is based on. The GitHub branch only moves forward.
- A pull request merged or closed on GitHub closes its Oak branch. An Oak branch merged or closed in Oak closes its pull request and removes its GitHub branch.
- Commits pushed to `oak/<name>` on GitHub come back as one commit on the Oak branch, carrying the last one's author. Oak shows the account that connected the repository as the one that pushed it.
- `main` merged into the GitHub branch ("Update branch") is merged into the Oak branch as well.
- A pull request opened on GitHub gets an Oak branch of the same name, with its title and body as the description. The sync doesn't retitle it or remove its branch. Pull requests from forks aren't brought in.
- If both sides changed different files, GitHub's commits come in and Oak's head goes out on top. If they changed the same file, or the GitHub branch was rewritten, the branch is left alone and the page says why.
- While GitHub makes `main`, `oak merge` asks for the branch's pull request to be squash-merged at that commit. `main` then arrives from GitHub and the Oak branch is closed. If GitHub declines, the branch stays open and the next `oak merge` says why.

A repository with encrypted paths syncs `main` only, and its branches aren't sent.

### Hidden folders

GitHub gets what every reader of the Oak repository may read: anyone, for a public repository, or every member who can read it, for a private one. A folder a path rule keeps from some of them stays on Oak.

- Each commit's files on GitHub are the ones those readers may read at that commit, so a rule that keeps a folder's history hidden is followed commit by commit.
- A commit that changed only hidden files isn't sent. One that changed hidden files and others is sent with the names of the other files it changed in place of its description, and the note "(also changes paths outside your view)".
- When a folder is opened, with or without its history, the next commit sends it whole as it is then. Commits already on GitHub stay as they were.
- Oak makes `main`: GitHub's copy has no hidden folders, so a commit made there would delete them.
- A public repository that shows the public [`main` up to a mark](marks.md#showing-the-public-main-up-to-a-mark) sends `main` up to that mark and no branches, and Oak makes `main`.
- Branches and pull requests aren't synced, since a branch's name and description can tell what it changes in a hidden folder.

## Import with oak clone

```bash
oak clone https://github.com/acme/web.git
oak clone git@github.com:acme/web.git
oak clone https://git.example.com/acme/web.git my-dir    # choose the directory
oak clone ../web my-dir                                  # a git repository on this machine
```

Oak runs `git clone --no-checkout` (your git credentials apply), creates an Oak repository, replays the history of the repository's default branch onto `main`, writes the files of the tip, and leaves you on a branch of your own there. The `.git` directory stays, for `oak pull` and `oak push` to [work with the remote](#work-on-a-github-repository).

A large history takes a while to convert. If the conversion stops part-way (Ctrl-C, a crash, a full disk), run the same command again: it picks up after the last commits it stored instead of starting over. It keeps its place in `.oak/git-import` until it finishes. The conversion stops on its own, keeping its place, when less than 2 GB of disk is left; free up space and run the command again. If `git clone` itself fails, git removes what it downloaded, and the next run starts from the beginning.

**What counts as a Git URL:** anything starting with `git@`, `ssh://`, `git://`, or `file://`; anything ending in `.git`; and github.com, gitlab.com, and bitbucket.org URLs, with or without `https://`. A path to a local folder that holds a git repository works too; start one next to you with `./`, since `acme/web` is always an Oak repository. For a self-hosted server over HTTPS, make sure the URL ends in `.git` so Oak doesn't read it as an Oak `org/repo`.

Oak-only flags (`--branch`, `--path`, `--detached`, `--from`, `--shallow`, `--server`, `--json`) are rejected with a Git URL. The importer always brings the whole history.

## Convert a checkout in place

```bash
cd my-existing-git-repo
oak init --import-git
```

Oak replays the Git history onto `main` and puts you on a personal branch at the tip. Your files are left exactly as they are: anything that differs from the last Git commit, like uncommitted changes, untracked files, or line endings Git converted on checkout, shows up in `oak status`. Your `.git` directory is untouched, so you can keep using Git alongside for a while. The import lists what is only there: branches with commits it didn't bring, tags, and stashes. Oak never deletes it. Before you do, check that you don't need any of those.

What Git has checked out becomes `main`. If that isn't the default branch (the one `origin` names, or else `main` or `master`), or no branch is checked out, Oak asks first. Without a terminal it refuses and imports nothing: run `git switch main`, then import. If the remote's default branch has changed since you cloned, `git remote set-head origin --auto` updates what Git knows. The output and the receipt's `git_branch` name the branch that was imported.

The one exception is files Git never checked out, as in a `git clone --no-checkout` or the folders a sparse checkout leaves out. Oak writes those from the last commit, so they don't show as deleted. A file you deleted yourself stays deleted.

On a terminal, plain `oak init` asks whether to import. Without one (scripts, agents, `--json`) it refuses until you choose: `--import-git` to import, or `--no-import-git` to start an empty repository beside the Git history. The same goes for a folder inside a Git repository: run the import in the repository's own folder, or start empty. With `--json`, the receipt's `git_import` field lists what was imported and anything left out.

## Publish what you imported

A CLI import lives on your machine until you push. The first push names the owner, which creates the repo on oak.space with the imported history on `main`:

```bash
oak push --repo acme/web
```

`oak push --plan --json --repo acme/web` shows what that first push would send, without sending anything. A history too large for one push is refused before anything is sent, with a pointer to `oak import`.

Then start working; see the [Quickstart](quickstart.md).

### If a push names a '.git' file

Oak 0.139 and earlier could commit the `.git` file of a checked-out submodule or linked worktree, and a push of that commit is refused. Move your work to a new branch without it:

```bash
oak commit                          # drops the .git file; prints a commit hash
oak switch -c my-work --clean       # a new branch from main
oak restore --source HASH --force   # the files of that commit
oak commit
oak push
```

### If a push names a file with a backslash

Oak 0.139 and earlier imported Git files with a backslash in their name, and a push of that history is refused, even if a later commit removed the file. Export the branch, which keeps what you did since, and import the result. That leaves the file out, and the whole branch becomes `main` there:

```bash
oak export ../web-git
cd ../web-git
oak init --import-git
oak push --repo acme/web
```

## Import a large repository

```bash
oak import ~/src/linux --repo acme/linux
```

`oak import` reads a Git repository's history and publishes it straight to a new repository on the server, without converting it into a local Oak repo first. It works through the history a window at a time (about 1,000 commits or 1 GB of new file content). For each window it uploads the new files, then moves the new repository's `main` forward, then drops its local copy of those files. Disk use stays around one window, however large the history.

- ORG/REPO is created if it doesn't exist, and must not have history of its own.
- If the import stops, run the same command again. It resumes where `main` stopped.
- Progress goes to stderr, one line per window. With `--json`, stdout gets one receipt at the end.
- `--scratch DIR` chooses where the working files and resume state go (default: under your cache directory). They're removed when the import finishes.
- `--window-commits N` and `--window-mb N` size the windows.
- `--dry-run` converts the whole history and reports what would be uploaded, and how long each phase took, without contacting the server.

When it's done, get a checkout with `oak clone acme/linux --shallow`. The same things are kept and left out as with the other imports, listed below.

## What's preserved

**Kept:**

- The commit graph in order, including both parents of merge commits.
- Every commit's author, email, message, and committer timestamp.
- File modes: regular, executable, and symlinks.

**Left out, and listed when it happens:**

- **Submodules.** Oak has no submodule concept. In a checkout you convert in place, the files of a submodule you have checked out show up as new files; the `.git` file in it is never committed.
- **Paths Oak can't track**: names that aren't valid UTF-8 or that hold control characters or a backslash, any `.git` or `.oakroot` path component, and anything under `.oak/`. They're dropped from every commit. A file with such a name stays on disk in a checkout you convert in place; rename it, or ignore it in `.oakignore`, before you commit.
- **Octopus merges** (three or more parents) keep their first two parents.
- **History before a shallow clone's cut-off.** A shallow Git clone imports from its oldest fetched commits.

**Not imported:**

- **Only one line of history** comes across: the checked-out `HEAD`. Other branches aren't recreated.
- **Tags.** Oak has no tags; refer to commits by hash.
- **Signatures, time zones, and a committer who isn't the author.** `oak clone <git-url>` and `oak init --import-git` keep them on your machine for [`oak export`](#export-back-to-git), but they don't go to the server.
- **Git LFS content.** Files tracked by LFS come across as their pointer files, and the import lists them. To bring the current content, clone with Git with `git-lfs` installed, run `oak init --import-git` there, and `oak commit`: the real files differ from the pointers, so the commit stores them. Older versions stay pointers.

`oak clone <git-url>` refuses a repository whose tip tracks files under `.oak/hooks` (or anything else under `.oak/` besides what Oak tracks), because Oak runs `.oak/hooks` on commit. In a checkout made with `git clone`, Oak doesn't run hooks that git tracks, and it won't open or create a repository in a folder where git tracks Oak's own files, such as `.oak/oak.db`.

Your `.gitignore` keeps working: Oak reads it when there's no `.oakignore`.

## Upload a folder

When creating a repo on oak.space, you can upload a folder from your computer instead of starting empty: choose **Upload a folder**, or drop one on the page. Anything in a dropped folder that the browser can't read is named before you import. The import form has presets for Godot, Unity, and Unreal projects that skip their generated directories. Files can also be uploaded into an existing repo from its page.

## Export back to Git

```bash
oak export ../web-as-git
oak export ../web-main --branch main --git-branch main
```

`oak export` writes an Oak branch's history (by default the current one) into a new git repository and checks it out, ready to push anywhere.

- Every commit on the branch comes across with its author, message, and timestamp, so exporting the same history twice gives the same Git commit ids. Local `oak init --import-git` and `oak clone <git-url>` imports keep the original Git commit bytes, including signatures, in the local Oak database. Export from that database preserves IDs when the tree and parent IDs match, even after removing `.git`. Filtering files or cutting history changes IDs from the first affected commit onward. Older imports, fresh clones from an Oak server, and server-only `oak import` histories lack those local bytes and use reconstructed commits. The commits Oak makes on `main` are by the account that pushed, at `NAME@users.noreply.oak.space`.
- Merges within the branch keep both parents. A squash-merge on `main` exports as one commit, the way it reads on Oak.
- Every tracked file is written as Oak stores it. Your `.gitignore`, `.gitattributes`, hooks, and signing settings don't change what's exported. Three things are left out, and listed: [encrypted paths](encrypted-paths.md), unless you pass `--decrypt`, a `.git` file an older version of Oak committed, which Git can't hold, and versions of a file the server no longer has ([forgotten](retention.md) or expired).
- A checkpoint with no message gets `oak: <hash>` as its Git message.
- From a shallow clone, the Git history starts at the oldest commit the clone has. Export from a full clone for all of it. A sparse clone needs the left-out directories first (`oak sparse add`).

| Flag | Effect |
|---|---|
| `-b, --branch` | The Oak branch to export (default: current). |
| `--git-branch` | Name of the branch in the Git repo (default: same as the Oak branch). |
| `-f, --force` | Write into a destination that isn't empty. In an existing Git repo this overwrites the branch and leaves the working tree alone. |
| `--decrypt PATH` | Write this encrypted path as plaintext. Needs its key here. Repeatable. |
