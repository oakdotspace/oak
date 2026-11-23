# Plans and limits

Oak is free while it's in beta, and every organization gets the same allowances. Paid plans will come after the beta, and we'll say so well ahead of time. If you need more than this, email [zach@oak.space](mailto:zach@oak.space).

## Per organization

| | |
|---|---|
| Storage | 100 GiB |
| Files stored | 2 million |
| Repositories | 1,000 |
| Members | No limit |

Storage and files are counted after deduplication: content shared between repositories, or between versions of a file, counts once, and each distinct version of a file is one file. An organization's usage is on its Settings page, and at `GET /api/orgs/{slug}/storage`.

A push that would go over either allowance is refused, and nothing it carried is stored. For an organization's first 7 days the allowances are 10 GiB and 200,000 files.

## Other limits

| | |
|---|---|
| Open branches per repository | 2,000,000 |
| Open branches per external contributor in a repository | 20 |
| Data in one push | 25 GiB |
| File versions in one push | 50,000 |
| Organizations you can own | 10 |

## New accounts

An account made with the email signup form can push and create repositories and organizations once you open the link we email you; Settings can send a new one. For its first 7 days an account can own 2 organizations and create 10 repositories a day.
