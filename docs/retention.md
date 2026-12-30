# Retention

A retention rule keeps only the newest versions of the files under a directory. Older versions keep their commits and history, but Oak stops serving their content and reclaims the storage. It's for directories whose old contents you don't need: build output, exported datasets, rendered assets, large binaries that change often.

```bash
oak retention set build/artifacts --keep 3   # the newest 3 versions of each file
oak retention                                # list rules and what they've expired
oak retention remove build/artifacts
```

## What counts as a version

A version is a distinct content of a file on `main`. Walking `main` from the newest commit back, the first N distinct contents of each path keep their bytes and older ones expire. A file reverted to an old content counts that content as new again, so it's kept.

The deepest matching rule wins: `assets/` can keep 5 versions while `assets/raw/` keeps 1. A rule for `/` covers the whole repository. A rule keeps 1 to 10,000 versions, and a repository can have 100 rules.

Commits on branches don't count as versions, but their content under a rule expires too once it's old and no longer in use, so editing a file 30 times on a branch doesn't keep 30 copies.

## What is always kept

- **Everything an open branch points at.** The current tree of `main` and of every open branch is complete. A closed branch's old content can expire like any other history, and once it's deleted the branch can't be reopened.
- **Content a file outside the rule uses.** If the same bytes are also in a directory without a rule, they stay.
- **Recent content.** A version newer than 24 hours keeps its bytes even if it's past the limit.

## What happens to an expired version

- **History is untouched.** Commits, trees and hashes stay as they were, so `oak log` and every hash check work as before. Only the old version's bytes go.
- **Clone and pull skip it.** Checking out an old commit leaves those files out. `oak clone --shallow` never needs them.
- **The web and raw API say so.** Opening an expired version shows that it expired; `GET /api/:owner/:name/raw/:commit/*path` answers `410 Gone`.
- **Storage is reclaimed after 7 days.** Until then, removing or loosening the rule brings the versions back. After that, the versions are gone for good: they keep showing as expired even if the rule is removed.
- **Files from before the repository's first rule can stay stored.** Oak stops serving their expired versions like any other, but a small file that was stored together with others keeps its bytes on our side. To erase a file, use [`oak forget`](#forgetting-a-file).

Older CLIs can't skip expired versions, so a full clone or pull that needs them fails and asks you to upgrade or clone `--shallow`.

## Forgetting a file

`oak forget` erases a file that should never have been committed: a key, a password, someone's personal data.

```bash
oak forget config/prod.env
```

It shows what would go, then asks you to type the path. Scripts pass `--yes`. Unlike a rule, it acts at once, it covers every branch, and **it can't be undone**.

- **Every version goes except the one on `main` now.** To erase that one too, first merge a change that removes or replaces the file.
- **Commits keep their hashes.** The history still shows the path and when it changed, clones and pulls skip the content, and nobody has to clone again.
- **The same content goes at every path**, on every branch. The command lists the other paths, and the open branches that have it. A branch that added it can't merge until it removes the file, and anyone who opens one gets it without that file. (Older CLIs can't open such a branch at all.) If `main` has the same content anywhere, that content stays.
- **It can't be added again.** A push with a commit that adds the content is refused. Branches from before you forgot it can still be pushed.

What it doesn't do:

- **It can't reach copies people already have.** If the file held a password or a key, change it.
- **The hash stays in the history.** Someone who guesses a short or predictable content can check the guess against the hash.
- **A linked git repository keeps its copy.** [Syncing](git.md) stops when it needs the forgotten content, since git needs every version.

Oak stops serving the content right away. A small file's stored bytes are deleted within a few hours, and a large file's within about a day. A download link handed out just before can work for up to an hour, a public repository's page or file someone opened just before can be served from a cache for as long, and backups keep a copy for a limited time.

Only organization owners and admins can forget a file, and each time is in the organization's audit log.

## Managing rules

Organization owners and admins change rules, from the repository's **Settings → Retention** or the CLI. Every change is in the organization's audit log, with the rule before and after. Anyone who can read the repository can list the rules.

```bash
oak retention --json                        # rules, expired counts, can_edit
oak retention set / --keep 100 --repo acme/data
```

Rules take effect on the next retention run, which a change queues right away; repositories are also rechecked daily.

The same operations are on the [HTTP API](api.md): `GET`, `PUT` (`{"path", "keep_versions"}`) and `DELETE ?path=` on `/api/:owner/:name/retention`, and `POST /api/:owner/:name/retention/run` queues a run. To forget a file, `GET /api/:owner/:name/retention/forget?path=FILE` says what would go, and `POST` to the same path with `{"path", "versions"}` erases it; `versions` is the number the `GET` gave, and `409` means it has changed since.
