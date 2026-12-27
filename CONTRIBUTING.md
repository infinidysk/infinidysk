# Contributing to infinidysk

> [!IMPORTANT]
> infinidysk does not accept direct pull requests. The best way to contribute is by opening a clear [bug report](https://github.com/infinidysk/infinidysk/issues/new?template=bug_report.yml) or [feature request](https://github.com/infinidysk/infinidysk/issues/new?template=feature_request.yml).

## Why we don't accept direct pull requests

infinidysk is built with a proprietary internal development process and follows strict guidelines for feature scope, architecture, and product design.

Reviewing an external pull request carefully takes more than reading a diff. Every change has to fit our internal workflow, match our streaming and design invariants, stay within scope, and be tested and owned after it merges. Building changes ourselves from a precise issue is faster and keeps every change on one workflow with the same tests, benchmarks, and standards.

This policy is about our development process and scope discipline, not the quality of anyone's work. We gladly welcome bug reports, feature requests, and root-cause notes — they directly guide what we fix and build next.

Unsolicited pull requests will be closed without merging. Please open an issue instead of spending time preparing a pull request. If you have already traced a bug or prototyped a fix, share your findings or link to your branch in an issue; we may implement the change differently or decline it if it falls outside scope.

## Contributor labels

Maintainers use [the vouch list](.github/VOUCHED.td) to mark trusted and banned accounts. A vouch does not grant write access or change the pull request policy above.

- The [Vouch action](https://github.com/mitchellh/vouch/tree/v1.5.0/action/check-user) checks each PR author. The PR gets one of `vouch:trusted`, `vouch:unvouched` or `vouch:denounced`. Bots and people with write access count as trusted. Anyone can comment `/recheck-vouch` on a PR to refresh the author's label.
- Issues get a vouch label only when the author is on the list. Everyone else can report issues as usual.
- A ban closes new issues and PRs from that account and those the author reopens. Adding a ban leaves existing work open. Maintainers can reopen a closed item.

To update the list, add `github:username` to vouch for someone or `-github:username reason` to ban them. Remove the entry to clear the decision. CI checks the list for invalid or duplicate logins. Once the change reaches `main`, the **Contribution labels** workflow refreshes open issues and PRs. Maintainers can also run it manually.

PR size counts added and deleted lines, ignoring whitespace and blank lines. Separate test files count only when there are no other changed lines. Inline tests count with their source file.

| Label | Changed lines |
| --- | --- |
| `size:XS` | 0–9 |
| `size:S` | 10–29 |
| `size:M` | 30–99 |
| `size:L` | 100–499 |
| `size:XL` | 500–999 |
| `size:XXL` | 1,000 or more |

## Report a bug

Use the [bug report form](https://github.com/infinidysk/infinidysk/issues/new?template=bug_report.yml) (or pick from the [issue forms](https://github.com/infinidysk/infinidysk/issues/new/choose)). Search [existing issues](https://github.com/infinidysk/infinidysk/issues) first; if an issue already covers the problem, add what's new there instead of opening a duplicate.

A helpful bug report includes:

- **One problem per issue.** Separate unrelated issues so each can be tracked and fixed cleanly.
- **Your version and setup.** Say whether you run 2.x (`ghcr.io/infinidysk/infinidysk-next`) or 1.x (`ghcr.io/infinidysk/infinidysk`), the exact version or image tag (including test build names such as `edge-…`), and how you installed it.
- **What you observed first.** Describe what happened, the smallest reliable steps to reproduce it, and what you expected, before sharing any theory about the cause.
- **Logs and diagnostics.** See [Reporting a bug](https://www.infinidysk.com/v2/help/reporting/) for details:
  - On 2.x, download a support pack from the **System** page (or attach `/config/logs/infinidysk.log`).
  - For playback problems, include a **read trace** from the UI.
  - For upgrade or migration problems, include the output of `import-report`.
  - On 1.x, generate a support pack under **Settings → Support → Generate & download**.
- **Technical notes (optional).** If you found the cause or have a fix in mind, put it in a separate section at the end. Pointing to the files involved or including a short excerpt is welcome.

> [!CAUTION]
> Never post Usenet credentials, passwords, API keys, tokens, NZB contents, or other private data. Never include movie, show, episode, album, book, or release names — describe files generically instead (for example, "stored RAR5 episode" or "obfuscated 7z archive"). infinidysk supports legally obtained content only; reports involving copyright infringement will be closed.

## Request a feature

Use the [feature request form](https://github.com/infinidysk/infinidysk/issues/new?template=feature_request.yml). Search [existing issues](https://github.com/infinidysk/infinidysk/issues) first — if the idea is already there, react with a thumbs-up (👍) instead of opening a duplicate. Thumbs-up counts are tracked as Votes on our project board and help us prioritize feature work.

Before opening a request:

- **New features go into 2.x only.** 1.x (the `v1` branch) gets bug fixes only.
- **Check what is already built or not ported yet.** Read the [Status section in README.md](README.md#status) and the [1.x to 2.x feature comparison](https://www.infinidysk.com/v2/whats-new/#feature-comparison).
- **Describe the problem, not just a solution.** Explain the use case, who it helps, and any workarounds or alternatives you considered.
- **Keep scope in mind.** infinidysk favors opinionated defaults over toggles, one global segment cache, a managed provider catalog, and playback performance first. Compressed archives cannot be streamed. Even well-written requests may be declined if they fall outside scope.

## Other ways to help

- **Provider catalog updates.** If your Usenet provider is missing from the catalog, or its hostname, port, or backbone changed, open a [feature request](https://github.com/infinidysk/infinidysk/issues/new?template=feature_request.yml) or [bug report](https://github.com/infinidysk/infinidysk/issues/new?template=bug_report.yml) with the details.
- **Documentation.** If a page on [infinidysk.com](https://www.infinidysk.com/) is wrong, outdated, or missing, open an issue in [infinidysk/docs](https://github.com/infinidysk/docs/issues) or in this repository.
- **Testing pre-release builds.** Running `edge` or `nightly` images and reporting regressions early helps catch issues before a stable release.
- **Community support.** Join [Discord](https://discord.gg/DAya7W6QMa) for quick questions, troubleshooting, and helping other users.

## Security vulnerabilities

Do not report security vulnerabilities in a public issue. Use **Report a vulnerability** on the repository's [Security tab](https://github.com/infinidysk/infinidysk/security/advisories/new) to report them privately.

## Forking and license

infinidysk is open source under the [MIT License](LICENSE). You are welcome to fork the repository, build from source (see [Development in README.md](README.md#development)), and maintain your own changes — we simply do not merge external pull requests back into this repository.
