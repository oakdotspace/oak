# Plans and limits

Oak is free while it's in beta, and every organization gets the same allowances. Paid plans will come after the beta, and we'll say so well ahead of time; [Pricing](pricing.md) has what we plan to charge. If you need more than this, email [zach@oak.space](mailto:zach@oak.space).

## Per organization

| | |
|---|---|
| Storage | 100 GiB |
| Files stored | 2 million |
| Repositories | 1,000 |
| Members | No limit |
| [Pages](pages.md#limits) sites | 50 |

Storage and files are counted after deduplication within each repository: content shared between files, or between versions of a file, counts once. A small file counts as one file for each distinct version, and a large one is stored in [chunks](internals.md#chunks) of about 1 MB that each count as a file. The same file in two repositories counts in both. An organization's usage is on its Settings page, and at `GET /api/orgs/{slug}/storage`.

A push that would go over either allowance is refused, and nothing it carried is stored. For an organization's first 7 days the allowances are 10 GiB and 200,000 files.

## Other limits

| | |
|---|---|
| Open branches per repository | 2,000,000 |
| Open branches per external contributor in a repository | 20 |
| Data in one push | No limit |
| Size of a file | No limit |
| File versions in one push | 50,000 |
| Files and folders in one version of a repository | 1,000,000 |
| Files and folders in a change shown on the web | 200,000 |
| Folders inside folders | 256 |
| Organizations you can own | 10 |
| Organizations you can own with no repositories | 3 |

## Request rates

Pushes, pulls, merges and page views have no rate limit. Changes to settings and access have one of 20 a second, after a burst of 600, and making, deleting, moving or archiving repositories and organizations has one of 2 a second, after a burst of 200. Signed out, the lookups that `oak clone` makes for file contents have one of 50 a second for each address, after a burst of 3,000. One account can have 4,096 requests running at once. Past any of these the answer is `429` with a `Retry-After` header.

Two versions of a text file with tens of thousands of differing lines on each side are not merged line by line: the file is a conflict. A diff that would show more than 50,000 lines of a file is not shown on the site.

## New accounts

An account made with the email signup form can push and create repositories and organizations once you open the link we email you; Settings can send a new one. For its first 7 days an account can own 2 organizations and create 10 repositories a day.
