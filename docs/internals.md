# How Oak works

What Oak stores, how it moves between your machine and the server, and how the server decides who sees what. Oak is written in Rust, and the CLI is one binary.

## The model

A repository has one `main`, and it lives on the server. Every branch starts from `main`'s head and merges back into it; branches don't stack on each other.

A commit is a checkpoint with no message. The branch description says what the branch does. Merging is done by the server: it squashes the branch into one commit on `main` whose message is the description, and that commit keeps a pointer to the branch's last commit, so the branch's own history stays reachable.

Commits stay on your machine until you push them. `oak pull` brings your branch up to date and merges in new commits from `main`. There's no staging area and no stash: `oak commit` takes everything, or the paths you name.

## Snapshots and hashes

Each commit points at a manifest, the full snapshot of the tree, stored as one tree object per directory as in git. A directory that didn't change between two commits is the same tree, shared by its hash, so comparing two commits skips every directory whose hash matches.

Everything is addressed by its BLAKE3 hash. Storing the same content twice costs nothing.

## Chunks

Files are split into variable-length chunks with [FastCDC](https://www.usenix.org/system/files/conference/atc16/atc16-paper-xia.pdf). The content decides where a chunk ends, so an edit near the top of a large file changes only the chunks around it. Each chunk is hashed, each file records its list of chunks, and push and pull send only the chunks the other side doesn't have. Small files are sent and stored together in packs, which a clone downloads in ranges.

On the server, an organization's repositories share chunk storage, but a repository can only read content that was published to it or sent to it. Knowing a file's hash doesn't get you its content.

## Your checkout

A checkout is your files plus `.oak/`, which holds one SQLite database (`.oak/oak.db`) with commits, trees, branch state and file content.

For parallel work, `oak start` and `oak worktree add` make another checkout of the same repository on its own branch, copying what's already local instead of downloading it again. One branch is checked out in at most one place. See [agents](agents.md).

A [shallow clone](sparse-clones.md) leaves out history, and a sparse one checks out only the folders you name.

## Checking what the server sends

The client recomputes the hash of every commit and tree it receives and refuses anything that doesn't match. When you can't read some folders, or asked for only some, the server sends a *view*: each commit rebuilt over the tree you're allowed, with its own hash, which the client checks the same way. When you push from a view, the server puts the folders you couldn't see back into your commits.

## Access

Access is given to [groups](groups.md). A repository is readable by the groups and people it is granted to, by its organization's owners and admins, and by everyone if it is public.

[Path rules](path-permissions.md) narrow that per folder: a rule names a folder, the group that owns it, who else may read or write it, and whether changes to it need the owner group's approval before they merge. A folder you can't read is left out of clones, pulls, the web pages and the API, and so are branches and commits that touch it.

[Encrypted paths](encrypted-paths.md) are encrypted on your machine, names included, so the server stores and serves only ciphertext for them. Nothing else in a repository is encrypted that way.

A commit can be [signed](signing.md) with an SSH key. The signature travels beside the commit, so signing doesn't change its hash.

## Timelines and marks

[Roots](roots.md) are separate timelines inside one repository, each with its own head. A root started from a `main` commit is a release line.

[Marks](marks.md) are named pointers to commits on `main`, such as `server-prod`, that people and bots move forward to record what passed or what's deployed. A machine can follow a mark and deploy each commit it moves to. Oak runs none of your code; tests and deploys run wherever you run them.

## Git

`oak clone <git-url>` and `oak import` bring a git history into Oak, and `oak export` writes an Oak history back into git with the same commit ids it was imported with. `oak bridge` keeps a git repository in step with an Oak one, and can send open branches to GitHub as pull requests. See [git](git.md).

## Compared with Mercurial and Fossil

Oak takes the manifest from [Mercurial](https://www.mercurial-scm.org/wiki/Design) and the single database file from [Fossil](https://fossil-scm.org). Unlike Fossil, Oak stores content as chunks rather than whole files in the database, and a branch has a name and a description rather than being a tag on a commit. Oak has no wiki, issue tracker or forum.

## The server

oak.space is a Rust server with PostgreSQL for metadata and object storage for content. The web pages are rendered on the server.

Questions about the internals? Email [zach@oak.space](mailto:zach@oak.space) or join the [Discord](https://oak.space/discord).
