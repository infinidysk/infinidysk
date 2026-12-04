# API browser files

The optional API browser at `/api/v1/docs` (`crates/infinidysk/src/admin/docs.rs`) serves
these files. It is on only with `INFINIDYSK_API_DOCS=true`.

- `scalar.js.gz`: `dist/browser/standalone.js` from the npm package `@scalar/api-reference`,
  packed with `gzip -9 -n`. MIT; `SCALAR_LICENSE` and `THIRD_PARTY_NOTICES` come from the
  same package.
- `index.html`: the page. It loads `scalar.js`, then `boot.js`.
- `boot.js`: our Scalar options. Every feature that calls Scalar's servers stays off, and the
  page's content security policy blocks requests to other hosts.
- `sab.json`: the SABnzbd API at `/api`, written by hand because its handlers build JSON
  without types. Each mode is its own path key, such as `/api?mode=queue&name=delete`; OpenAPI
  allows no query in a path, but Scalar merges it into the request. A test checks that it
  documents every mode in `sab::MODES`. Change it with `src/sab.rs`.

| Upstream | Value |
|---|---|
| Version | 1.87.0 |
| npm integrity | `sha512-nJCqFZI/tP3zkcfLeBOikyMzrYsOSg4Ra17bfqM5anHRE61HjsnEWcyonSon9doyZ1ML0RxcdEMiGV1SaclLXw==` |
| SHA-256 of `standalone.js` | `3741576b93012c57dea6454651bd9f008ef015ff1ffa899d25c86060898b5502` |

The file is committed instead of installed: npm cannot install one file, and the package
would pull several hundred packages into `ui/package-lock.json` that nothing runs.

## Updating

Each version adds about 1.4 MB to the repository. Update for a security fix or a feature we
want, not for every release.

1. Run `./update.sh <version>`. It checks the download against the registry's integrity
   hash, then replaces the files and rewrites the version in this table and in `index.html`.
2. Read the new option names in `@scalar/types` and adjust `boot.js` when one changed.
3. Run infinidysk with `INFINIDYSK_API_DOCS=true` and open `/api/v1/docs`. Check that the
   browser console shows no blocked request, that the network panel shows only this origin,
   and that a request sent from the page works while signed in.
