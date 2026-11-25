# Git

Import a git history into Oak, export an Oak history back to git, or keep one side following the other. All of it runs in the `oak` CLI on your machine and needs `git` on your `PATH`; the server doesn't talk to git.

| You want to… | Use |
|---|---|
| Bring a Git repo over from its URL | `oak clone <git-url>` |
| Convert a Git checkout you already have | `oak init --import-git` |
| Bring over a large repository without a local Oak copy | `oak import` |
| Start a repo from a folder in the browser | Upload a folder |
| Get the history back out as Git | `oak export` |
| Keep a repository in step with GitHub | Settings → GitHub |
| Keep a Git repository following `main` | `oak bridge push` |
| Keep `main` following a Git repository | `oak bridge pull` |
| Review Oak branches as GitHub pull requests | `oak bridge branches` |

## Sync with GitHub

Open the repository's **Settings → GitHub**, name a GitHub repository as `owner/name`, and say where `main` is made:

- **GitHub:** `main` follows GitHub's default branch. Merging a branch in Oak merges its pull request there, so GitHub's checks and branch rules apply. An empty Oak repository is filled with the GitHub history by the first sync. Changes made straight on Oak's `main`, such as an upload, are refused.
- **Oak:** merges happen in Oak, and `main` is sent to the GitHub branch. Commits pushed straight to that branch on GitHub stop the sync, which says so; move them to a pull request.

Either way, open branches and pull requests go in both directions, the way [Branches as pull requests](#branches-as-pull-requests) describes. A sync runs when you push, when GitHub reports a push or a pull request, and every few minutes. The page shows when the last one was, what went wrong if it failed, and any branches it left alone.

To connect a repository:

- You're an owner or admin of the Oak organization, and an admin of the GitHub repository. Link your GitHub account to Oak first, so GitHub can confirm that.
- Oak's GitHub App is installed on the GitHub repository. The page links to it.
- Both repositories are public, or both are private.
- No [path rule](path-permissions.md) keeps a folder from some readers. A sync reads as an owner or admin, so it would send that folder to GitHub. Run `oak bridge` yourself there, as an account that reads only what GitHub should hold.

Syncs act as the person who connected it. If they stop being an admin on either side, syncs stop and say so until another admin connects it again. You can change where `main` is made once the two are in step. **Disconnect** stops syncing and leaves both repositories as they are.

Oak keeps no GitHub token. Each sync uses one that reaches that repository only and lasts an hour.

## Import with oak clone

```bash
oak clone https://github.com/acme/web.git
oak clone git@github.com:acme/web.git
oak clone https://git.example.com/acme/web.git my-dir    # choose the directory
```

Oak runs `git clone` (your git credentials apply), creates an Oak repository, replays the history onto `main`, and leaves you on a branch of your own at the tip. It then offers to delete the `.git` directory, and keeps it if you decline or there's no terminal. If the import fails, the destination is removed so you can run the command again.

**What counts as a Git URL:** anything starting with `git@`, `ssh://`, or `git://`; anything ending in `.git`; and github.com, gitlab.com, and bitbucket.org URLs. For a self-hosted server over HTTPS, make sure the URL ends in `.git` so Oak doesn't read it as an Oak `org/repo`.

Oak-only flags (`--branch`, `--path`, `--detached`, `--from`, `--json`) are rejected with a Git URL. The importer always brings the checked-out history.

## Convert a checkout in place

```bash
cd my-existing-git-repo
oak init --import-git
```

Oak replays the Git history onto `main` and puts you on a personal branch at the tip. Your files are left exactly as they are: anything that differs from the last Git commit, like uncommitted changes, untracked files, or line endings Git converted on checkout, shows up in `oak status`. Your `.git` directory is untouched, so you can keep using Git alongside for a while; on a terminal Oak offers to remove it.

The one exception is files Git never checked out, as in a `git clone --no-checkout` or the folders a sparse checkout leaves out. Oak writes those from the last commit, so they don't show as deleted. A file you deleted yourself stays deleted.

On a terminal, plain `oak init` asks whether to import. Without one (scripts, agents, `--json`) it refuses until you choose: `--import-git` to import, or `--no-import-git` to start an empty repository beside the Git history. With `--json`, the receipt's `git_import` field lists what was imported and anything left out.

## Publish what you imported

A CLI import lives on your machine until you push. The first push names the owner, which creates the repo on oak.space with the imported history on `main`:

```bash
oak push --repo acme/web
```

`oak push --plan --json --repo acme/web` shows what that first push would send, without sending anything. A history too large for one push is refused before anything is sent, with a pointer to `oak import`.

Then start working; see the [Quickstart](quickstart.md).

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

- **Submodules.** Oak has no submodule concept.
- **Paths Oak can't track**: names that aren't valid UTF-8 or that hold control characters, any `.git` or `.oakroot` path component, and anything under `.oak/`. They're dropped from every commit.
- **Octopus merges** (three or more parents) keep their first two parents.
- **History before a shallow clone's cut-off.** A shallow Git clone imports from its oldest fetched commits.

**Not imported:**

- **Only one line of history** comes across: the checked-out `HEAD`. Other branches aren't recreated.
- **Tags.** Oak has no tags; refer to commits by hash.
- **Git LFS content.** Files tracked by LFS come across as their pointer files.

`oak clone <git-url>` refuses a repository whose checkout puts files under `.oak/hooks` (or anything else under `.oak/` besides what Oak tracks), because Oak runs `.oak/hooks` on commit.

Your `.gitignore` keeps working: Oak reads it when there's no `.oakignore`.

## Upload a folder

When creating a repo on oak.space, you can upload a folder from your computer instead of starting empty. The import form has presets for Godot, Unity, and Unreal projects that skip their generated directories. Files can also be uploaded into an existing repo from its page.

## Export back to Git

```bash
oak export ../web-as-git
oak export ../web-as-git --branch main --git-branch main
```

`oak export` writes an Oak branch's history (by default the current one) into a new git repository and checks it out, ready to push anywhere.

- Every commit on the branch comes across with its author, message, and timestamp, so exporting the same history twice gives the same Git commit ids. A history imported from Git exports back to the commits it came from. The commits Oak makes on `main` are by the account that pushed, at `NAME@users.noreply.oak.space`.
- Merges within the branch keep both parents. A squash-merge on `main` exports as one commit, the way it reads on Oak.
- Every tracked file is written as Oak stores it. Your `.gitignore`, `.gitattributes`, hooks, and signing settings don't change what's exported.
- A checkpoint with no message gets `oak: <hash>` as its Git message.
- From a shallow clone, the Git history starts at the oldest commit the clone has. Export from a full clone for all of it. A sparse clone needs the left-out directories first (`oak sparse add`).

| Flag | Effect |
|---|---|
| `-b, --branch` | The Oak branch to export (default: current). |
| `--git-branch` | Name of the branch in the Git repo (default: same as the Oak branch). |
| `-f, --force` | Write into a destination that isn't empty. In an existing Git repo this overwrites the branch and leaves the working tree alone. |
| `--tree-only --at <commit>` | Write just one commit's files, without history or Git. |

## Keep a Git repository in step

```bash
oak clone acme/web                          # a full clone, not --shallow
cd web
oak bridge push git@github.com:acme/web.git
oak bridge push                             # later: sends only what is new
oak bridge status
```

`oak bridge push` writes each commit on `main` that the Git repository doesn't have yet to its `main` branch and pushes it. Tools that read Git, such as a build or deploy pipeline, can then follow a repository whose history is made in Oak. Run it after merges or on a schedule; a run with nothing new changes nothing.

- One Git commit per Oak commit, with the same author, message and time. On `main` that is one Git commit per merged branch, with the branch's description as its message. The commit ids are the ones `oak export` gives.
- The first run takes the Git repository as a URL or a path and remembers it. Your Git credentials apply.
- The Git branch can be empty, or hold the history the Oak repository was imported from. In that case the existing Git commits are matched with the Oak commits imported from them and left exactly as they are, and Oak's newer commits go on top.
- It only moves the Git branch forward. If the branch holds commits that didn't come from Oak, or Oak's history no longer contains the last commit that was sent, it stops and changes nothing. Changes made on the Git side don't come back this way; see Follow a Git repository for a repository that still merges in Git.
- It sends what your clone holds. If [path rules](path-permissions.md) hide folders from the account that runs it, those folders are not in the Git repository, and a commit that only touched them has no Git commit.
- What has been sent is recorded in the Git repository under `refs/oak/bridge`, so any full clone can carry on from the last run.

| Flag | Effect |
|---|---|
| `-b, --branch` | The Oak branch to send (default: `main`). |
| `--git-branch` | The Git branch to write (default: `main`). |
| `--no-fetch` | Send what the clone already has, without asking the server for `main`'s latest commits first. |
| `--verify` | Before pushing, read every file at the head and check that Git holds exactly the same content. Names and file modes are checked on every run without it. |
| `--json` | One receipt: `oak_head`, `git_head`, `commits_written`, `commits_adopted`, `commits_unchanged`, `pushed`. |

A file larger than the Git host accepts fails the push with the host's message. Tags, submodules and LFS files on the Git side are left alone.

## Follow a Git repository

A team that still merges in Git can keep an Oak repository following it. Import the Git repository, say that Git leads `main`, and bring new commits in as they land:

```bash
git clone --mirror git@github.com:acme/web.git web.git
oak import web.git --repo acme/web
oak bridge lead git --repo acme/web --git git@github.com:acme/web.git

# later, as often as you like
git -C web.git fetch
oak bridge pull web.git --repo acme/web
```

- `oak bridge pull` publishes the commits Git has gained since the last run, one Oak commit per Git commit, the same way the import did. A run with nothing new does nothing.
- While Git leads, `main` takes commits only this way, so the two histories can't go separate ways. Uploading a file or reverting a commit on Oak is refused with a message saying that changes land in Git.
- `oak merge` still works, through Git: it records that the branch should be merged, and the next `oak bridge branches` run (below) squash-merges the branch's pull request on GitHub at the commit you asked for. GitHub's checks and branch rules apply. `main` then arrives from Git with the next `oak bridge pull`, and the Oak branch is closed. If GitHub declines, the branch stays open and the next `oak merge` says why.
- `oak bridge lead` and `oak bridge pull` take an organization owner or admin.
- `oak bridge pull` starts from the commit map the import kept, so run it on the machine that ran the import, or pass that directory with `--scratch`.
- `oak bridge lead oak --repo acme/web` hands `main` to Oak: merges work again, Git's commits are refused, and `oak bridge push` sends `main` out to the same Git repository without rewriting what is there. `oak bridge lead off` removes the link.

Switch from one to the other only when both sides are at the same commit: bring Git's last commits in first.

## Branches as pull requests

```bash
cd web                          # the checkout oak bridge push uses
export OAK_GITHUB_TOKEN=...     # or GITHUB_TOKEN, or a GitHub App (below)
oak bridge branches
```

`oak bridge branches` sends every open Oak branch to the linked Git repository as the Git branch `oak/<name>`, and on GitHub opens a pull request for it into the linked branch. Checks and review tools that run on pull requests then run on work made in Oak. Run it after pushes, or on a schedule.

- A branch goes as the files at its head. Each run adds one Git commit holding the branch's changes against the commit on `main` it is based on, so a pull request shows the branch's own changes and the Git branch only moves forward.
- The pull request's title is the first line of the branch's description and its body is the rest. Change the description and the next run updates the pull request.
- A pull request merged or closed on GitHub closes its Oak branch. An Oak branch merged or closed in Oak closes its pull request and removes its Git branch.
- Commits pushed to `oak/<name>` in Git come back to Oak: the files they changed become one commit on the Oak branch. It carries the last Git commit's author, and Oak shows the account the bridge pushes with.
- `main` merged into the Git branch (GitHub's "Update branch") is merged into the Oak branch as well.
- A pull request opened in Git gets an Oak branch of the same name, with the pull request's title and body as its description. From then on the two stay in step on the Git branch its author made; the bridge doesn't retitle the pull request or remove that branch. Pull requests from forks aren't brought in.
- If both sides changed different files, Git's commits come in and Oak's head goes out on top. If they changed the same file, or the Git branch was rewritten, the branch is left alone and the run says why. `oak bridge branches --prefer-oak <name>` then puts Oak's files on top of whatever the Git branch holds, keeping Git's commits as history.
- A branch with no changes yet waits, so starting a branch doesn't open an empty pull request.
- Without a token, or with a Git repository that isn't on GitHub, branches are sent and pull requests are left to you.

For a GitHub App instead of a token, set `OAK_GITHUB_APP_ID` to the app's id and `OAK_GITHUB_APP_KEY` to the path of its private key. The app needs read and write access to contents and pull requests on the repository. Oak signs in as the app's installation for the run; the token lasts an hour and isn't stored.

## Let the server run it

[Sync with GitHub](#sync-with-github) is the same thing from the repository's settings. From the CLI:

```bash
oak bridge lead git --repo acme/web --git https://github.com/acme/web.git --hosted on
oak bridge lead --repo acme/web          # shows the last run
```

- `oak bridge lead --repo acme/web` shows when the last run was and whether it worked. Owners and admins also see what each step did, or the error.
- `--hosted off` stops it. The link, and everything already in step, stays.
- `--hosted on` asks for the same things connecting in settings does, and is refused with the reason otherwise.
- Pointing a hosted link at another repository turns hosting off. Turn it on again to confirm.
- A server that isn't set up to run the bridge refuses `--hosted on`; run the commands yourself there.
