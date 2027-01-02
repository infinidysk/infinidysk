# Changelog

## [2.6.0](https://github.com/infinidysk/infinidysk/compare/v2.5.0...v2.6.0) (2027-01-02)


### Features

* **debrid:** stream torrents from a TorBox or Real-Debrid account ([#2517](https://github.com/infinidysk/infinidysk/issues/2517)) ([@hoivikaj](https://github.com/hoivikaj)) ([da58923](https://github.com/infinidysk/infinidysk/commit/da589234bf1c07d9c1ecb5a6ace66e3855e078f4))
* **import:** Scryer can now be added as an Arr for movies, series and anime ([#2513](https://github.com/infinidysk/infinidysk/issues/2513)) ([@hoivikaj](https://github.com/hoivikaj)) ([c67ece0](https://github.com/infinidysk/infinidysk/commit/c67ece0af2e64cff5225dbf39621ca305033b7a6))

## [2.5.0](https://github.com/infinidysk/infinidysk/compare/v2.4.0...v2.5.0) (2027-01-01)


### Features

* **api:** export infinidysk_waiting_reads to Prometheus ([#2415](https://github.com/infinidysk/infinidysk/issues/2415)) ([@hoivikaj](https://github.com/hoivikaj)) ([bb08fad](https://github.com/infinidysk/infinidysk/commit/bb08fad9aec8caaa23e2ef7a1827bdb746081e8e))
* **auth:** let administrators reset a forgotten password from the host ([#2449](https://github.com/infinidysk/infinidysk/issues/2449)) ([@hoivikaj](https://github.com/hoivikaj)) ([dcf2602](https://github.com/infinidysk/infinidysk/commit/dcf2602127a135bec4e74764da687d25c09c8e67))
* **import:** leave out compressed subtitles instead of failing the release ([#2497](https://github.com/infinidysk/infinidysk/issues/2497)) ([@hoivikaj](https://github.com/hoivikaj)) ([3c3cfb0](https://github.com/infinidysk/infinidysk/commit/3c3cfb068882139986a47a082b0f6adae8a590f0)), refs [#2496](https://github.com/infinidysk/infinidysk/issues/2496)
* **import:** support HolyArrs movie and show libraries ([#2477](https://github.com/infinidysk/infinidysk/issues/2477)) ([@hoivikaj](https://github.com/hoivikaj)) ([270bb88](https://github.com/infinidysk/infinidysk/commit/270bb88473ae31c0890da870df8711987ffc93a2))
* **queue:** apply the saved user agent to NZB requests ([#2469](https://github.com/infinidysk/infinidysk/issues/2469)) ([@hoivikaj](https://github.com/hoivikaj)) ([d737c33](https://github.com/infinidysk/infinidysk/commit/d737c33829319c624a4ef5d53891dfb13d0d56e8))
* **ui:** add a navy sidebar to the light theme, first steps for new installs, and logs that pause while you read ([#2480](https://github.com/infinidysk/infinidysk/issues/2480)) ([@hoivikaj](https://github.com/hoivikaj)) ([59a504d](https://github.com/infinidysk/infinidysk/commit/59a504d37b3053ff75b510d0bd47776b18b05f51))
* **ui:** group advanced settings and choose how long to keep completed download history ([#2452](https://github.com/infinidysk/infinidysk/issues/2452)) ([@hoivikaj](https://github.com/hoivikaj)) ([2cd4c64](https://github.com/infinidysk/infinidysk/commit/2cd4c64ee22da9a1f0e234f6f84f6b9eac01862f))
* **ui:** place experimental PAR2 storage after advanced repair settings ([#2453](https://github.com/infinidysk/infinidysk/issues/2453)) ([@hoivikaj](https://github.com/hoivikaj)) ([3c0686e](https://github.com/infinidysk/infinidysk/commit/3c0686ec8ba80d5718eecf63c96d76cc6e6e2bbc))
* **ui:** search settings by name, effect or related word ([#2473](https://github.com/infinidysk/infinidysk/issues/2473)) ([@hoivikaj](https://github.com/hoivikaj)) ([898ab72](https://github.com/infinidysk/infinidysk/commit/898ab72ea57664cf753b8ec971edfd6d1496fc60))
* **ui:** see the step and progress of every running job, and when an import stands still ([#2479](https://github.com/infinidysk/infinidysk/issues/2479)) ([@hoivikaj](https://github.com/hoivikaj)) ([4145b3a](https://github.com/infinidysk/infinidysk/commit/4145b3a823632e8513109a2ba8561b35c9e383d7))
* **ui:** separate Arr and streaming client keys in Download client settings ([#2423](https://github.com/infinidysk/infinidysk/issues/2423)) ([@hoivikaj](https://github.com/hoivikaj)) ([341a665](https://github.com/infinidysk/infinidysk/commit/341a665c489c49ad6414f29fb48a60c97873ca7a))
* **webdav:** control WebDAV and FUSE deletions in advanced settings ([#2454](https://github.com/infinidysk/infinidysk/issues/2454)) ([@hoivikaj](https://github.com/hoivikaj)) ([819fd8f](https://github.com/infinidysk/infinidysk/commit/819fd8f864578e2a9d9dd29557492887b9049f9a))


### Bug Fixes

* **api:** move cache directory previews off the FUSE runtime ([#2468](https://github.com/infinidysk/infinidysk/issues/2468)) ([@hoivikaj](https://github.com/hoivikaj)) ([14f53aa](https://github.com/infinidysk/infinidysk/commit/14f53aa601c1d234f59ed9b3028e6422389ddd90))
* **api:** separate archive update eligibility from container detection ([#2446](https://github.com/infinidysk/infinidysk/issues/2446)) ([@hoivikaj](https://github.com/hoivikaj)) ([852e88a](https://github.com/infinidysk/infinidysk/commit/852e88a6cba9226cd3f895131ad04cadb71570d3))
* **db:** fail a SQLite backup when the repair store cannot open ([#2421](https://github.com/infinidysk/infinidysk/issues/2421)) ([@hoivikaj](https://github.com/hoivikaj)) ([d5cf32c](https://github.com/infinidysk/infinidysk/commit/d5cf32cc649fddbcc29277563a4088f0c13a8962))
* **db:** index the first health check per state and recheck reason ([#2484](https://github.com/infinidysk/infinidysk/issues/2484)) ([@hoivikaj](https://github.com/hoivikaj)) ([fc03743](https://github.com/infinidysk/infinidysk/commit/fc037434cd58f0e41efd38b8c74de60d5f163d41))
* **db:** start reliably after an upgrade with a large SQLite library ([#2506](https://github.com/infinidysk/infinidysk/issues/2506)) ([@hoivikaj](https://github.com/hoivikaj)) ([3b5e5f8](https://github.com/infinidysk/infinidysk/commit/3b5e5f8f5bb0355184fd7371b0cc9261e2858daf))
* **deps:** Bump @fontsource-variable/geist from 5.3.1 to 6.0.1 in /ui ([#2461](https://github.com/infinidysk/infinidysk/issues/2461)) ([@dependabot](https://github.com/dependabot)[bot]) ([1553fbc](https://github.com/infinidysk/infinidysk/commit/1553fbc04d7d727c6b65dc2b918092c663161d3c))
* **deps:** Bump @fontsource-variable/geist-mono in /ui ([#2459](https://github.com/infinidysk/infinidysk/issues/2459)) ([@dependabot](https://github.com/dependabot)[bot]) ([af78ef7](https://github.com/infinidysk/infinidysk/commit/af78ef7140dbfb967879ab28e960628939d28f07))
* **deps:** Bump glob from 15.0.9 to 15.0.20 in /ui ([#2478](https://github.com/infinidysk/infinidysk/issues/2478)) ([@dependabot](https://github.com/dependabot)[bot]) ([c0ca2f3](https://github.com/infinidysk/infinidysk/commit/c0ca2f39aa2de85f1a816fb117365a00dc7aa024))
* **deps:** Bump minimatch from 11.0.10 to 11.0.31 in /ui ([#2451](https://github.com/infinidysk/infinidysk/issues/2451)) ([@dependabot](https://github.com/dependabot)[bot]) ([a5936fc](https://github.com/infinidysk/infinidysk/commit/a5936fc3e7fff83e853cc4e082f79228b97e6d6f))
* **deps:** Bump quick_cache from 0.7.0 to 1.0.0 ([#2460](https://github.com/infinidysk/infinidysk/issues/2460)) ([@dependabot](https://github.com/dependabot)[bot]) ([5440b43](https://github.com/infinidysk/infinidysk/commit/5440b439247aff4c5c14c0795b06b80337cc8731))
* **deps:** Bump the cargo-minor-patch group with 3 updates ([#2504](https://github.com/infinidysk/infinidysk/issues/2504)) ([@dependabot](https://github.com/dependabot)[bot]) ([852ba93](https://github.com/infinidysk/infinidysk/commit/852ba931b4f306eb7cd21aa026eaba5a2883bfcd))
* **deps:** Bump the cargo-minor-patch group with 8 updates ([#2458](https://github.com/infinidysk/infinidysk/issues/2458)) ([@dependabot](https://github.com/dependabot)[bot]) ([7f33f17](https://github.com/infinidysk/infinidysk/commit/7f33f17c6ba04729ea58cf70d939b8aafa750ba3))
* **deps:** Bump the npm-minor-patch group in /ui with 4 updates ([#2503](https://github.com/infinidysk/infinidysk/issues/2503)) ([@dependabot](https://github.com/dependabot)[bot]) ([060d32d](https://github.com/infinidysk/infinidysk/commit/060d32d28fd82a5e62dd7d7e3e42a23259f68d1a))
* **deps:** Bump the npm-minor-patch group in /ui with 8 updates ([#2457](https://github.com/infinidysk/infinidysk/issues/2457)) ([@dependabot](https://github.com/dependabot)[bot]) ([828cb6a](https://github.com/infinidysk/infinidysk/commit/828cb6a6409a98b1d16768a05ae721e7323f3e1d))
* **health:** keep Remove unlinked files fast on PostgreSQL with a large library ([#2485](https://github.com/infinidysk/infinidysk/issues/2485)) ([@hoivikaj](https://github.com/hoivikaj)) ([1cd6447](https://github.com/infinidysk/infinidysk/commit/1cd6447294cce0f36841b9ab789da42a66843bc1))
* **health:** Remove unlinked files no longer deletes files in use behind a root folder that links elsewhere ([#2489](https://github.com/infinidysk/infinidysk/issues/2489)) ([@hoivikaj](https://github.com/hoivikaj)) ([bd1ef19](https://github.com/infinidysk/infinidysk/commit/bd1ef194dc41baf0f5f932de1bfffca5ee8f0039))
* **import:** a slow Sonarr or Radarr no longer holds up imports, health checks and other events during the library check ([#2491](https://github.com/infinidysk/infinidysk/issues/2491)) ([@hoivikaj](https://github.com/hoivikaj)) ([d8f621a](https://github.com/infinidysk/infinidysk/commit/d8f621ae77a9bf2f3c7a30d575cc6bd5e68632db))
* **import:** accept Arr webhooks below /sabnzbd ([#2486](https://github.com/infinidysk/infinidysk/issues/2486)) ([@hoivikaj](https://github.com/hoivikaj)) ([e4a425c](https://github.com/infinidysk/infinidysk/commit/e4a425c2c8583e1760091f3e0613def9bf8fe825))
* **import:** extend bulk Arr timeouts and space out reconciliation retries ([#2483](https://github.com/infinidysk/infinidysk/issues/2483)) ([@hoivikaj](https://github.com/hoivikaj)) ([548312a](https://github.com/infinidysk/infinidysk/commit/548312af67f0fd7f0678ebc1ee39de0925a0d025))
* **import:** fail when a split part or a needed file is missing ([#2498](https://github.com/infinidysk/infinidysk/issues/2498)) ([@hoivikaj](https://github.com/hoivikaj)) ([07a7fc1](https://github.com/infinidysk/infinidysk/commit/07a7fc164dab7bdf8c7172caa7a0a0e1bf0b54c3))
* **import:** files in use are no longer deleted after a Sonarr or Radarr database is restored ([#2490](https://github.com/infinidysk/infinidysk/issues/2490)) ([@hoivikaj](https://github.com/hoivikaj)) ([ab3393d](https://github.com/infinidysk/infinidysk/commit/ab3393d3cf490dab143261aa554542cee96fe8c8))
* **import:** keep handed off files when a commit is not confirmed ([#2426](https://github.com/infinidysk/infinidysk/issues/2426)) ([@hoivikaj](https://github.com/hoivikaj)) ([329c5b5](https://github.com/infinidysk/infinidysk/commit/329c5b5eb34dfa1eef4ad3e07da80c5484d02625))
* **import:** preserve 1.x WebDAV password precedence ([#2450](https://github.com/infinidysk/infinidysk/issues/2450)) ([@hoivikaj](https://github.com/hoivikaj)) ([cc6426b](https://github.com/infinidysk/infinidysk/commit/cc6426b30097537325f2bf5cb72fdc1074123c92))
* **import:** recover files with a leading repost and check duplicate NZB part numbers ([#2438](https://github.com/infinidysk/infinidysk/issues/2438)) ([@hoivikaj](https://github.com/hoivikaj)) ([47bac2a](https://github.com/infinidysk/infinidysk/commit/47bac2ad393cf82fe604b74f4e437f19d8a55809))
* **import:** skip Decypharr system entries and accept older codec v2 windows ([#2470](https://github.com/infinidysk/infinidysk/issues/2470)) ([@hoivikaj](https://github.com/hoivikaj)) ([952094f](https://github.com/infinidysk/infinidysk/commit/952094fa5b4d2bc647f49cd499721c4bbdd6f402))
* **import:** take over Decypharr local downloads that its STRM export still plays ([#2488](https://github.com/infinidysk/infinidysk/issues/2488)) ([@hoivikaj](https://github.com/hoivikaj)) ([d91e66c](https://github.com/infinidysk/infinidysk/commit/d91e66cb98455deb7564fa8a9af929d4520d547c))
* **import:** use each RAR volume once when an NZB lists it several times ([#2499](https://github.com/infinidysk/infinidysk/issues/2499)) ([@hoivikaj](https://github.com/hoivikaj)) ([bb7d2bc](https://github.com/infinidysk/infinidysk/commit/bb7d2bcbba3ce4d158db60a24b479e6fcebeacb8))
* **mount:** adopt infinidysk-fuse 0.15 and preserve separate lookup timeouts ([#2430](https://github.com/infinidysk/infinidysk/issues/2430)) ([@hoivikaj](https://github.com/hoivikaj)) ([b6bd23d](https://github.com/infinidysk/infinidysk/commit/b6bd23d91b273cc69802b7bae3efb66808ae14ac))
* **mount:** recover a mount that ended while it started on some newer kernels ([#2487](https://github.com/infinidysk/infinidysk/issues/2487)) ([@hoivikaj](https://github.com/hoivikaj)) ([c2cb5e1](https://github.com/infinidysk/infinidysk/commit/c2cb5e185574a547bccec2060617f07dd6762337))
* **mount:** wait for session cleanup and guard the final unmount against peer recovery ([#2431](https://github.com/infinidysk/infinidysk/issues/2431)) ([@hoivikaj](https://github.com/hoivikaj)) ([a43274b](https://github.com/infinidysk/infinidysk/commit/a43274b03ea095955543943f489c862f9673c10d))
* **nntp:** prevent TLS certificate errors for Supernews users ([#2411](https://github.com/infinidysk/infinidysk/issues/2411)) ([@hoivikaj](https://github.com/hoivikaj)) ([9c09f23](https://github.com/infinidysk/infinidysk/commit/9c09f2347c3ddf22f276beae565466ba58a44d04))
* **sab:** send SABnzbd/5.2.0 as the shared NZB download User-Agent ([#2413](https://github.com/infinidysk/infinidysk/issues/2413)) ([@hoivikaj](https://github.com/hoivikaj)) ([81f39ca](https://github.com/infinidysk/infinidysk/commit/81f39ca93c56dc597613a8d75f3fd153abd23de4))
* **stream:** keep later viewers from losing read-ahead during playback ([#2436](https://github.com/infinidysk/infinidysk/issues/2436)) ([@hoivikaj](https://github.com/hoivikaj)) ([8d8560f](https://github.com/infinidysk/infinidysk/commit/8d8560f67581dd88c6aec3cb75edc5497f40884c))
* **ui:** performance presets keep your disk cache, and Settings works better on phones and by keyboard ([#2464](https://github.com/infinidysk/infinidysk/issues/2464)) ([@hoivikaj](https://github.com/hoivikaj)) ([56a4096](https://github.com/infinidysk/infinidysk/commit/56a4096e7927f84e9700c8ea30b44a56498e92e7))
* **ui:** settings search finds the right setting first, and Health and Queue stay still while they load ([#2474](https://github.com/infinidysk/infinidysk/issues/2474)) ([@hoivikaj](https://github.com/hoivikaj)) ([8d5c5d9](https://github.com/infinidysk/infinidysk/commit/8d5c5d947f98db5aa959bc27d0d58ab9bd3b0834))
* **ui:** stored keys are no longer replaced by accident, and Download client settings are clearer ([#2429](https://github.com/infinidysk/infinidysk/issues/2429)) ([@hoivikaj](https://github.com/hoivikaj)) ([1a99d68](https://github.com/infinidysk/infinidysk/commit/1a99d6802a9a540f3df2ee855c80df46fcf1b0df))
* **ui:** the page says when infinidysk is away, and no longer loses your unsaved settings ([#2476](https://github.com/infinidysk/infinidysk/issues/2476)) ([@hoivikaj](https://github.com/hoivikaj)) ([1bfb27c](https://github.com/infinidysk/infinidysk/commit/1bfb27c264ed5a03afe0e54958449cb7e947a58f))
* **ui:** the settings links in the Explorer and Health messages work again ([#2493](https://github.com/infinidysk/infinidysk/issues/2493)) ([@hoivikaj](https://github.com/hoivikaj)) ([c9aa991](https://github.com/infinidysk/infinidysk/commit/c9aa991b863c649ae01004dd7ae70be0c6d7154f))


### Performance Improvements

* **mount:** report a smaller read size for directories ([#2437](https://github.com/infinidysk/infinidysk/issues/2437)) ([@hoivikaj](https://github.com/hoivikaj)) ([2a1703b](https://github.com/infinidysk/infinidysk/commit/2a1703b8925621f3b91bd86322ae75b2a1a8c102))
* **stream:** grow read-ahead for sustained direct reads of large articles ([#2414](https://github.com/infinidysk/infinidysk/issues/2414)) ([@hoivikaj](https://github.com/hoivikaj)) ([9c71e1f](https://github.com/infinidysk/infinidysk/commit/9c71e1fc01dabd0fcf2ede25a6fc3b925611c139))


### Build System

* **deps:** Bump rust-toolchain from 1.100.1 to 1.101.0 ([#2455](https://github.com/infinidysk/infinidysk/issues/2455)) ([@dependabot](https://github.com/dependabot)[bot]) ([07bd306](https://github.com/infinidysk/infinidysk/commit/07bd3068491076b00180963e91ac073715269411))

## [2.4.0](https://github.com/infinidysk/infinidysk/compare/v2.3.0...v2.4.0) (2026-12-25)


### Features

* **api:** rewrite provider speed tests with playback priority and byte budgets ([#2268](https://github.com/infinidysk/infinidysk/issues/2268)) ([@hoivikaj](https://github.com/hoivikaj)) ([dfa41ad](https://github.com/infinidysk/infinidysk/commit/dfa41add0dc19d81e271d56310fc4f76db481a21))
* **api:** send notifications for imports, file health and provider outages ([#2242](https://github.com/infinidysk/infinidysk/issues/2242)) ([@hoivikaj](https://github.com/hoivikaj)) ([11f9c82](https://github.com/infinidysk/infinidysk/commit/11f9c82ee335a3ff437c872e654572343b3db9b6))
* **api:** show import, file and provider names in notifications ([#2326](https://github.com/infinidysk/infinidysk/issues/2326)) ([@hoivikaj](https://github.com/hoivikaj)) ([c038f03](https://github.com/infinidysk/infinidysk/commit/c038f03f44b7107c0f47670ab23a0e570a930bd1))
* **api:** tell slow Usenet from an overloaded server in Prometheus, support packs and logs ([#2275](https://github.com/infinidysk/infinidysk/issues/2275)) ([@hoivikaj](https://github.com/hoivikaj)) ([5ab0e99](https://github.com/infinidysk/infinidysk/commit/5ab0e99c23dd22e7dd9a756a4d6336c132a5af66))
* **health:** keep PAR2 repairs and recovery data in private S3-compatible storage ([#2263](https://github.com/infinidysk/infinidysk/issues/2263)) ([@hoivikaj](https://github.com/hoivikaj)) ([d1f4cf3](https://github.com/infinidysk/infinidysk/commit/d1f4cf3d7ba4fe446c4d34b2991ae851af387dc0))
* **health:** show why repair cleanup paused and how to resolve it ([#2235](https://github.com/infinidysk/infinidysk/issues/2235)) ([@hoivikaj](https://github.com/hoivikaj)) ([da0f72a](https://github.com/infinidysk/infinidysk/commit/da0f72a04f21cba543649acd398ec9be3f0f36b9))
* **health:** turn on PAR2 repair in Settings → Health monitoring ([#2384](https://github.com/infinidysk/infinidysk/issues/2384)) ([@hoivikaj](https://github.com/hoivikaj)) ([b757ece](https://github.com/infinidysk/infinidysk/commit/b757ece72eb640546a544a2152096af501e6f531))
* **par2:** estimate remaining source work for the current repair set ([#2346](https://github.com/infinidysk/infinidysk/issues/2346)) ([@hoivikaj](https://github.com/hoivikaj)) ([09c2d9d](https://github.com/infinidysk/infinidysk/commit/09c2d9d4312b8142bad185684199ae0555e27932))
* **par2:** report measured counts for the active repair phase ([#2344](https://github.com/infinidysk/infinidysk/issues/2344)) ([@hoivikaj](https://github.com/hoivikaj)) ([8df03bb](https://github.com/infinidysk/infinidysk/commit/8df03bbeb05a628e7352dcfe333212e0eb705205))
* **queue:** mark completed imports as seen without deleting history ([#2252](https://github.com/infinidysk/infinidysk/issues/2252)) ([@hoivikaj](https://github.com/hoivikaj)) ([1b89dc9](https://github.com/infinidysk/infinidysk/commit/1b89dc99526e1291915111d177ea87e8a7c59c5a))
* **queue:** verify decoded article offsets on opt-in imports ([#2324](https://github.com/infinidysk/infinidysk/issues/2324)) ([@hoivikaj](https://github.com/hoivikaj)) ([2cee297](https://github.com/infinidysk/infinidysk/commit/2cee2977ad28c63c8bbe4ee0bc3baebe4584552d)), refs [#2026](https://github.com/infinidysk/infinidysk/issues/2026)
* **ui:** manage and test notification destinations in Settings ([#2243](https://github.com/infinidysk/infinidysk/issues/2243)) ([@hoivikaj](https://github.com/hoivikaj)) ([4f56c9b](https://github.com/infinidysk/infinidysk/commit/4f56c9b522ff916fce551abbc1659bcbe5c5eecd))


### Bug Fixes

* **api:** group completed import notifications in 30-second windows ([#2262](https://github.com/infinidysk/infinidysk/issues/2262)) ([@hoivikaj](https://github.com/hoivikaj)) ([861327c](https://github.com/infinidysk/infinidysk/commit/861327cf3bbf624561e971fd1b316cd791c72a42))
* **api:** parse refs tails, app authors and subject links in release notes ([#2391](https://github.com/infinidysk/infinidysk/issues/2391)) ([@hoivikaj](https://github.com/hoivikaj)) ([d199cb4](https://github.com/infinidysk/infinidysk/commit/d199cb4377253d356d970e80e4c5a661627e61d2))
* **api:** prevent provider speed tests from failing early or burning data on small budgets ([#2269](https://github.com/infinidysk/infinidysk/issues/2269)) ([@hoivikaj](https://github.com/hoivikaj)) ([4a32711](https://github.com/infinidysk/infinidysk/commit/4a327115970b2d6d8ee9b5f0f742ecfb86828020))
* **api:** return JSON 401/404 for unknown /api/v1 paths ([#2259](https://github.com/infinidysk/infinidysk/issues/2259)) ([@hoivikaj](https://github.com/hoivikaj)) ([2f3ade0](https://github.com/infinidysk/infinidysk/commit/2f3ade076a736cab0f19add4f66c01e39896ccaa)), refs [#2257](https://github.com/infinidysk/infinidysk/issues/2257)
* **arr:** keep downloads that another Arr still links to ([#2290](https://github.com/infinidysk/infinidysk/issues/2290)) ([@hoivikaj](https://github.com/hoivikaj)) ([823203c](https://github.com/infinidysk/infinidysk/commit/823203c7a3ab1a37a9885ef9d5923cf184297d05))
* **db:** direct restore space warnings to the database disk ([#2328](https://github.com/infinidysk/infinidysk/issues/2328)) ([@hoivikaj](https://github.com/hoivikaj)) ([b8fdfd7](https://github.com/infinidysk/infinidysk/commit/b8fdfd7f8b0b06401242d256427fdfc89e285a49))
* **db:** retain verified PAR2 bucket keys after the last reference is removed ([#2330](https://github.com/infinidysk/infinidysk/issues/2330)) ([@hoivikaj](https://github.com/hoivikaj)) ([e12fbde](https://github.com/infinidysk/infinidysk/commit/e12fbde11221af10a27905a508aff43529fc8a6c)), refs [#2265](https://github.com/infinidysk/infinidysk/issues/2265)
* **deps:** Bump lzma-rust2 from 0.26.1 to 0.27.0 ([#2368](https://github.com/infinidysk/infinidysk/issues/2368)) ([@dependabot](https://github.com/dependabot)[bot]) ([4451234](https://github.com/infinidysk/infinidysk/commit/44512341b2d880118fef2f61f84a29fba5a48b98))
* **deps:** Bump postcss-selector-parser from 7.1.6 to 7.2.1 in /ui ([#2369](https://github.com/infinidysk/infinidysk/issues/2369)) ([@dependabot](https://github.com/dependabot)[bot]) ([9b8a323](https://github.com/infinidysk/infinidysk/commit/9b8a323b71baa9af88c8c523ccc65499832ace64))
* **deps:** Bump quick-xml from 0.42.0 to 0.43.0 ([#2367](https://github.com/infinidysk/infinidysk/issues/2367)) ([@dependabot](https://github.com/dependabot)[bot]) ([f1f2d83](https://github.com/infinidysk/infinidysk/commit/f1f2d8349ef24baed755038a9c97b48bbfff962e))
* **deps:** Bump the cargo-minor-patch group with 5 updates ([#2250](https://github.com/infinidysk/infinidysk/issues/2250)) ([@dependabot](https://github.com/dependabot)[bot]) ([56d0928](https://github.com/infinidysk/infinidysk/commit/56d09281a71ac632a79335d363acb7b4c1a9f17d))
* **deps:** Bump the npm-minor-patch group across 1 directory with 5 updates ([#2294](https://github.com/infinidysk/infinidysk/issues/2294)) ([@dependabot](https://github.com/dependabot)[bot]) ([63887ed](https://github.com/infinidysk/infinidysk/commit/63887ed95ae17a58767c530429f7e3153d8a7c3f))
* **deps:** Bump the npm-minor-patch group in /ui with 2 updates ([#2365](https://github.com/infinidysk/infinidysk/issues/2365)) ([@dependabot](https://github.com/dependabot)[bot]) ([50161de](https://github.com/infinidysk/infinidysk/commit/50161de3b32ec297ba1d4005adcf441ed7a90961))
* **deps:** Bump the npm-minor-patch group in /ui with 4 updates ([#2357](https://github.com/infinidysk/infinidysk/issues/2357)) ([@dependabot](https://github.com/dependabot)[bot]) ([0007e0e](https://github.com/infinidysk/infinidysk/commit/0007e0e0fa90f53e05dd4233fec2005551917f82))
* **deps:** Bump the npm-minor-patch group in /ui with 5 updates ([#2249](https://github.com/infinidysk/infinidysk/issues/2249)) ([@dependabot](https://github.com/dependabot)[bot]) ([6d7934c](https://github.com/infinidysk/infinidysk/commit/6d7934c0cc79c4b2f84ecb1c63c1742d2c5ad80d))
* **deps:** Bump tokio ([#2366](https://github.com/infinidysk/infinidysk/issues/2366)) ([@dependabot](https://github.com/dependabot)[bot]) ([dea4572](https://github.com/infinidysk/infinidysk/commit/dea45729e3ef23f1abdc22a603b760468b3648c1))
* **deps:** Bump zip from 9.9.0 to 9.10.0 in the cargo-minor-patch group ([#2299](https://github.com/infinidysk/infinidysk/issues/2299)) ([@dependabot](https://github.com/dependabot)[bot]) ([05aa92a](https://github.com/infinidysk/infinidysk/commit/05aa92aa82774ca6f35367ddcba78621c8b70fa1))
* **docker:** install Ubuntu security updates and drop the unused pebble binary ([#2278](https://github.com/infinidysk/infinidysk/issues/2278)) ([@hoivikaj](https://github.com/hoivikaj)) ([2b3f355](https://github.com/infinidysk/infinidysk/commit/2b3f35516887ab3d13955d47238c5ada00c949d4))
* faster UI loads, clean release notes, full app names and a clearer Queue "mark as seen" ([#2267](https://github.com/infinidysk/infinidysk/issues/2267)) ([@hoivikaj](https://github.com/hoivikaj)) ([e0e9b79](https://github.com/infinidysk/infinidysk/commit/e0e9b7929b36d38769c21bc0955c1c9184c98742))
* **import:** a lost or corrupt repair no longer retries the import forever ([#2377](https://github.com/infinidysk/infinidysk/issues/2377)) ([@hoivikaj](https://github.com/hoivikaj)) ([4d240f1](https://github.com/infinidysk/infinidysk/commit/4d240f180054a0880511dca0f381c2f0d6c7c82d))
* **import:** check a repaired file in full before a retried import publishes it ([#2376](https://github.com/infinidysk/infinidysk/issues/2376)) ([@hoivikaj](https://github.com/hoivikaj)) ([69da91f](https://github.com/infinidysk/infinidysk/commit/69da91fb9ca1f01811e303c38231deaccc16e3ea))
* **import:** prove files with a repaired listed article before a retry publishes them ([#2402](https://github.com/infinidysk/infinidysk/issues/2402)) ([@hoivikaj](https://github.com/hoivikaj)) ([c5a627f](https://github.com/infinidysk/infinidysk/commit/c5a627fdfcf19f273949a459423e5efd9995eca3))
* **import:** report a lost repair behind a wrong provider copy as missing ([#2379](https://github.com/infinidysk/infinidysk/issues/2379)) ([@hoivikaj](https://github.com/hoivikaj)) ([d3673ed](https://github.com/infinidysk/infinidysk/commit/d3673edc7f18a5a958ab47f7c6b1110ff54642dc))
* **import:** retry migration probes blocked by provider quotas ([#2291](https://github.com/infinidysk/infinidysk/issues/2291)) ([@hoivikaj](https://github.com/hoivikaj)) ([7a89e6b](https://github.com/infinidysk/infinidysk/commit/7a89e6b7c4d7377cffd0d14f3a57059f91b760be))
* **import:** season packs named only by episode keep their episode numbers ([#2373](https://github.com/infinidysk/infinidysk/issues/2373)) ([@hoivikaj](https://github.com/hoivikaj)) ([221cf89](https://github.com/infinidysk/infinidysk/commit/221cf89c5645ee6316ecaf619d09cc1dc999810c))
* **import:** stop multi-volume RAR imports from joining parts of different files ([#2363](https://github.com/infinidysk/infinidysk/issues/2363)) ([@hoivikaj](https://github.com/hoivikaj)) ([7b03111](https://github.com/infinidysk/infinidysk/commit/7b03111b5c859e8efe798bb93c5c46d9f632c577))
* **mount:** playback no longer fails at the moment a PAR2 repair is saved ([#2390](https://github.com/infinidysk/infinidysk/issues/2390)) ([@hoivikaj](https://github.com/hoivikaj)) ([6945a94](https://github.com/infinidysk/infinidysk/commit/6945a94c99ae57003e0fd17a0af1c44bcdeb4312))
* **mount:** prevent corrupted partial articles from reaching buffered FUSE readers or staying in the page cache ([#2260](https://github.com/infinidysk/infinidysk/issues/2260)) ([@hoivikaj](https://github.com/hoivikaj)) ([d131eb9](https://github.com/infinidysk/infinidysk/commit/d131eb980602ab6a6411b5057b6fc41015617b4a))
* **mount:** require a nonempty comm prefix for FUSE name recovery ([#2322](https://github.com/infinidysk/infinidysk/issues/2322)) ([@hoivikaj](https://github.com/hoivikaj)) ([6e8df90](https://github.com/infinidysk/infinidysk/commit/6e8df900472c22b1bdd4a16548709eadb0eab4ef))
* **nntp:** hand a new connection's slot to its worker after unlocking ([#2264](https://github.com/infinidysk/infinidysk/issues/2264)) ([@hoivikaj](https://github.com/hoivikaj)) ([ba50127](https://github.com/infinidysk/infinidysk/commit/ba50127349d306b19414866ee3cf836b12a96388))
* **nntp:** import posts with a missing file size or a swapped part range ([#2359](https://github.com/infinidysk/infinidysk/issues/2359)) ([@hoivikaj](https://github.com/hoivikaj)) ([6de6178](https://github.com/infinidysk/infinidysk/commit/6de61789d89583853fccfc7018db2bb581fcb673))
* **nntp:** parse 64-bit yEnc CRCs and check single-part pcrc32 ([#2358](https://github.com/infinidysk/infinidysk/issues/2358)) ([@hoivikaj](https://github.com/hoivikaj)) ([233ed6f](https://github.com/infinidysk/infinidysk/commit/233ed6f0d20f05e62be80a8b1c90ef7e4d2d41f2))
* **nntp:** place multipart articles that omit =ypart by part number ([#2355](https://github.com/infinidysk/infinidysk/issues/2355)) ([@hoivikaj](https://github.com/hoivikaj)) ([585286e](https://github.com/infinidysk/infinidysk/commit/585286e10c9b8ce5441c14bae3dfa9e749c0c6ac)), refs [#2314](https://github.com/infinidysk/infinidysk/issues/2314)
* **nntp:** prevent playback delays when a cancelled request leaves a download slot free ([#2310](https://github.com/infinidysk/infinidysk/issues/2310)) ([@hoivikaj](https://github.com/hoivikaj)) ([68f5738](https://github.com/infinidysk/infinidysk/commit/68f573877d287632f5e60b697651f684e1098538))
* **nntp:** saving provider settings no longer exceeds connection limits or triggers 502 pauses ([#2261](https://github.com/infinidysk/infinidysk/issues/2261)) ([@hoivikaj](https://github.com/hoivikaj)) ([c001c57](https://github.com/infinidysk/infinidysk/commit/c001c57e08d8d4002c6568511569decee6f722ff))
* **par2:** distinguish repair requests from decoded provider bytes ([#2340](https://github.com/infinidysk/infinidysk/issues/2340)) ([@hoivikaj](https://github.com/hoivikaj)) ([4da349f](https://github.com/infinidysk/infinidysk/commit/4da349fb55e3c32d1c796dcb95ae6b76543e4821))
* **par2:** explain the 4 GB repair limit and check for unused files sooner ([#2331](https://github.com/infinidysk/infinidysk/issues/2331)) ([@hoivikaj](https://github.com/hoivikaj)) ([b6f1905](https://github.com/infinidysk/infinidysk/commit/b6f19057ec6a508560bfaee1f30470a3bc9460c4))
* **par2:** keep existing repairs when local storage fills up ([#2327](https://github.com/infinidysk/infinidysk/issues/2327)) ([@hoivikaj](https://github.com/hoivikaj)) ([76aa377](https://github.com/infinidysk/infinidysk/commit/76aa377b094a6155d5e148990719e45942692812))
* **par2:** keep filenames consistent when PAR2 metadata repeats ([#2293](https://github.com/infinidysk/infinidysk/issues/2293)) ([@hoivikaj](https://github.com/hoivikaj)) ([0779b60](https://github.com/infinidysk/infinidysk/commit/0779b6076d1ed74a557743c1c087bc20798d4838))
* **par2:** keep files that had a repair, and stop repairs from repeating downloads ([#2383](https://github.com/infinidysk/infinidysk/issues/2383)) ([@hoivikaj](https://github.com/hoivikaj)) ([a9abb7d](https://github.com/infinidysk/infinidysk/commit/a9abb7d4280f4f6aafaa6b4fa9d6b9684610988b))
* **par2:** keep retry reasons visible while repairs and checks run ([#2334](https://github.com/infinidysk/infinidysk/issues/2334)) ([@hoivikaj](https://github.com/hoivikaj)) ([43818b2](https://github.com/infinidysk/infinidysk/commit/43818b27cee44f2387860779ef9c27f88f5534b2))
* **par2:** repair missing parts hidden by duplicate NZB entries ([#2307](https://github.com/infinidysk/infinidysk/issues/2307)) ([@hoivikaj](https://github.com/hoivikaj)) ([d23339e](https://github.com/infinidysk/infinidysk/commit/d23339e7d8e62b2bb367f40613f70446754e3de7))
* **par2:** require complete provider coverage for lost articles ([#2351](https://github.com/infinidysk/infinidysk/issues/2351)) ([@hoivikaj](https://github.com/hoivikaj)) ([f034870](https://github.com/infinidysk/infinidysk/commit/f034870a0516b19f269137b44a088a244f6d6946))
* **par2:** settle interrupted claims before starting queue and health ([#2342](https://github.com/infinidysk/infinidysk/issues/2342)) ([@hoivikaj](https://github.com/hoivikaj)) ([81de7c8](https://github.com/infinidysk/infinidysk/commit/81de7c813b3bd56e86bfc3fdd8183606cec69a10))
* **par2:** settle repair claims in the publication transaction ([#2338](https://github.com/infinidysk/infinidysk/issues/2338)) ([@hoivikaj](https://github.com/hoivikaj)) ([aa578e6](https://github.com/infinidysk/infinidysk/commit/aa578e6e8c02d885395f178e0e20971c09406099))
* **par2:** show which repair step is running and where it stopped ([#2335](https://github.com/infinidysk/infinidysk/issues/2335)) ([@hoivikaj](https://github.com/hoivikaj)) ([76cb3bd](https://github.com/infinidysk/infinidysk/commit/76cb3bd8e278bbe1eaeeba94fbf90204f183b144))
* **par2:** stop a PAR2 repair that cannot succeed without reading the whole release ([#2246](https://github.com/infinidysk/infinidysk/issues/2246)) ([@hoivikaj](https://github.com/hoivikaj)) ([92baa5c](https://github.com/infinidysk/infinidysk/commit/92baa5c7eff8db0a760cc6f98d9628824ef3f3ff))
* **queue:** a waiting import continues as soon as its PAR2 repair ends ([#2245](https://github.com/infinidysk/infinidysk/issues/2245)) ([@hoivikaj](https://github.com/hoivikaj)) ([b46f748](https://github.com/infinidysk/infinidysk/commit/b46f74872fe9acec0fb867d698e7b49af9dae731))
* **queue:** compare decoded surplus copies after provider fallback ([#2332](https://github.com/infinidysk/infinidysk/issues/2332)) ([@hoivikaj](https://github.com/hoivikaj)) ([e7d14c3](https://github.com/infinidysk/infinidysk/commit/e7d14c305c3ce5772314123fb71389c29a665eb8))
* **queue:** filter all finished history entries with finished_after_ms ([#2254](https://github.com/infinidysk/infinidysk/issues/2254)) ([@hoivikaj](https://github.com/hoivikaj)) ([6e363c1](https://github.com/infinidysk/infinidysk/commit/6e363c12607c02406fa50d9e857af516445ffb78))
* **queue:** import files when PAR2 restores a missing first article ([#2316](https://github.com/infinidysk/infinidysk/issues/2316)) ([@hoivikaj](https://github.com/hoivikaj)) ([a94e0a6](https://github.com/infinidysk/infinidysk/commit/a94e0a6e2a582be11a4ebf2dc9c834df2ada7061))
* **queue:** import healthy re-uploads that reuse a replaced release name ([#2271](https://github.com/infinidysk/infinidysk/issues/2271)) ([@hoivikaj](https://github.com/hoivikaj)) ([17c18ff](https://github.com/infinidysk/infinidysk/commit/17c18ff6f9e15d0587a69c6f89a85473a186f731))
* **queue:** let PAR2 recover damaged encrypted RAR4 and 7z headers ([#2337](https://github.com/infinidysk/infinidysk/issues/2337)) ([@hoivikaj](https://github.com/hoivikaj)) ([861df00](https://github.com/infinidysk/infinidysk/commit/861df00faae8e1d13c9704a3f101bb03771e3205))
* **queue:** prevent playback gaps after importing unevenly split files ([#2323](https://github.com/infinidysk/infinidysk/issues/2323)) ([@hoivikaj](https://github.com/hoivikaj)) ([e6fc99d](https://github.com/infinidysk/infinidysk/commit/e6fc99db3818c40e2b80140f0e2caad77b3ac2c9))
* **queue:** remeasure conflicting article layouts before import completes ([#2315](https://github.com/infinidysk/infinidysk/issues/2315)) ([@hoivikaj](https://github.com/hoivikaj)) ([13bbf3c](https://github.com/infinidysk/infinidysk/commit/13bbf3c52c038127c0e4470d51f6f4ea2060f369)), refs [#2026](https://github.com/infinidysk/infinidysk/issues/2026)
* **queue:** retain failed tail BODY probes through output mapping ([#2305](https://github.com/infinidysk/infinidysk/issues/2305)) ([@hoivikaj](https://github.com/hoivikaj)) ([1273229](https://github.com/infinidysk/infinidysk/commit/1273229e91c7f917163b2d7467f7b8977ddea0d7))
* **sab:** complete queue and slot fields for SABnzbd clients ([#2372](https://github.com/infinidysk/infinidysk/issues/2372)) ([@hoivikaj](https://github.com/hoivikaj)) ([8a7255a](https://github.com/infinidysk/infinidysk/commit/8a7255a5e55310f8f5b5612bd78338fb42e3186e))
* **stream:** keep playback from ending early when the last article times out ([#2312](https://github.com/infinidysk/infinidysk/issues/2312)) ([@hoivikaj](https://github.com/hoivikaj)) ([50abcb3](https://github.com/infinidysk/infinidysk/commit/50abcb387fcfd5506fda29d1f90b170e0cb8877e))
* **ui:** add missing German translations since [#2121](https://github.com/infinidysk/infinidysk/issues/2121) ([#2382](https://github.com/infinidysk/infinidysk/issues/2382)) ([@hoivikaj](https://github.com/hoivikaj)) ([d7f6a92](https://github.com/infinidysk/infinidysk/commit/d7f6a92f93a417f8fee5389a4f60df0b7d0d8e79))
* **ui:** fix the sidebar names that voice control reads and the faint column names of an empty Health table ([#2282](https://github.com/infinidysk/infinidysk/issues/2282)) ([@hoivikaj](https://github.com/hoivikaj)) ([4fc2209](https://github.com/infinidysk/infinidysk/commit/4fc220995aa91ad98b2e980b05056ecdbd9d0d0b))
* **ui:** keep cleared numbers and edits made during a settings save ([#2362](https://github.com/infinidysk/infinidysk/issues/2362)) ([@hoivikaj](https://github.com/hoivikaj)) ([5d8f8f3](https://github.com/infinidysk/infinidysk/commit/5d8f8f339d1a8ca3b5ca3a3df049cb6e9f5dfe8a))
* **ui:** keep the page readable to screen readers while the account menu is open ([#2306](https://github.com/infinidysk/infinidysk/issues/2306)) ([@hoivikaj](https://github.com/hoivikaj)) ([11fc9ab](https://github.com/infinidysk/infinidysk/commit/11fc9ab78c7ef97065df98fd5d02efdaaed38715))
* **ui:** keyboard focus, phone layouts and light-theme controls work across the admin UI ([#2266](https://github.com/infinidysk/infinidysk/issues/2266)) ([@hoivikaj](https://github.com/hoivikaj)) ([b7f58fb](https://github.com/infinidysk/infinidysk/commit/b7f58fb3fddce175dc3c6ba777cd7d5ae4fd28d6))
* **ui:** make settings and read traces easier to use on phones and with a keyboard ([#2386](https://github.com/infinidysk/infinidysk/issues/2386)) ([@hoivikaj](https://github.com/hoivikaj)) ([39d5b51](https://github.com/infinidysk/infinidysk/commit/39d5b51c3ae1b370e8a50a1d3add4b9f97d56bb8))
* **ui:** mark sampling gaps under the read-ahead overview ([#2401](https://github.com/infinidysk/infinidysk/issues/2401)) ([@hoivikaj](https://github.com/hoivikaj)) ([30f3bc8](https://github.com/infinidysk/infinidysk/commit/30f3bc89965f835ea01d188acd45d8cec72c1b27))
* **ui:** settings keep your edits and stay saveable after a failed save ([#2374](https://github.com/infinidysk/infinidysk/issues/2374)) ([@hoivikaj](https://github.com/hoivikaj)) ([65b1ef9](https://github.com/infinidysk/infinidysk/commit/65b1ef96f7d3c9a475430cb4eb795fc2aaefa44a))
* **ui:** stop provider and Arr edits from being lost or overwriting other changes ([#2387](https://github.com/infinidysk/infinidysk/issues/2387)) ([@hoivikaj](https://github.com/hoivikaj)) ([9fee405](https://github.com/infinidysk/infinidysk/commit/9fee405a96071073e24f1d4c19c49dc71c7274f4))


### Performance Improvements

* keep playback running when the log folder is slow or stalled ([#2283](https://github.com/infinidysk/infinidysk/issues/2283)) ([@hoivikaj](https://github.com/hoivikaj)) ([8e5d337](https://github.com/infinidysk/infinidysk/commit/8e5d3373bcdf490c411f642fcc6c4b0b5ca19cb0))
* **mount:** raise the Balanced FUSE background limit from 64 to 256 ([#2410](https://github.com/infinidysk/infinidysk/issues/2410)) ([@hoivikaj](https://github.com/hoivikaj)) ([2f38055](https://github.com/infinidysk/infinidysk/commit/2f380559f17799366991927c63c4377b0d3889f2))
* **nntp:** cut streaming CPU usage and eliminate cross-core thread contention ([#2273](https://github.com/infinidysk/infinidysk/issues/2273)) ([@hoivikaj](https://github.com/hoivikaj)) ([8c9d37e](https://github.com/infinidysk/infinidysk/commit/8c9d37ec1040de122b5e21b9129a5875c569d169))
* **nntp:** jumping in a playing file starts sooner when connections are busy ([#2409](https://github.com/infinidysk/infinidysk/issues/2409)) ([@hoivikaj](https://github.com/hoivikaj)) ([1e73d8b](https://github.com/infinidysk/infinidysk/commit/1e73d8b990b950d108121bb54ea41f1ba0a5919c))
* **nntp:** reduce CPU usage during TLS streaming from Usenet providers ([#2281](https://github.com/infinidysk/infinidysk/issues/2281)) ([@hoivikaj](https://github.com/hoivikaj)) ([252d0e1](https://github.com/infinidysk/infinidysk/commit/252d0e17051ebdd88613f9c1152675db4ca2db54))
* **par2:** repair several missing pieces faster and with less CPU ([#2353](https://github.com/infinidysk/infinidysk/issues/2353)) ([@hoivikaj](https://github.com/hoivikaj)) ([fc5a0c3](https://github.com/infinidysk/infinidysk/commit/fc5a0c3cf94b13fd09bea3fba05fc86e76fff1ba))
* **queue:** bound synchronous import STAT probes and skip RAR5 tail scans ([#2285](https://github.com/infinidysk/infinidysk/issues/2285)) ([@hoivikaj](https://github.com/hoivikaj)) ([7d78a7e](https://github.com/infinidysk/infinidysk/commit/7d78a7e016b4f4a9535b88c88feaeefef6567586))
* **stream:** cut wasted provider traffic and speed up seeks when skipping through files ([#2272](https://github.com/infinidysk/infinidysk/issues/2272)) ([@hoivikaj](https://github.com/hoivikaj)) ([0b5a9ee](https://github.com/infinidysk/infinidysk/commit/0b5a9ee3b3c0707387687b5b62bed9df525b2e69))
* **stream:** deliver the first bytes sooner after import ([#2313](https://github.com/infinidysk/infinidysk/issues/2313)) ([@hoivikaj](https://github.com/hoivikaj)) ([a0790cd](https://github.com/infinidysk/infinidysk/commit/a0790cdf845dacdab25f70c9047d4201512cc073))

## [2.3.0](https://github.com/infinidysk/infinidysk/compare/v2.2.0...v2.3.0) (2026-12-16)


### Features

* **db:** let admins delete the saved SQLite copy after switching to PostgreSQL ([#2233](https://github.com/infinidysk/infinidysk/issues/2233)) ([e95433a](https://github.com/infinidysk/infinidysk/commit/e95433adf08b154702c78e8bcea4aa5f3b5dc556))
* **import:** keep signed Decypharr STRM links playing during migration ([#2222](https://github.com/infinidysk/infinidysk/issues/2222)) ([311e614](https://github.com/infinidysk/infinidysk/commit/311e614db0b408f7a6bb296d5395cabc7d82db09))
* **import:** migrate Decypharr Usenet libraries and symlinks ([#2213](https://github.com/infinidysk/infinidysk/issues/2213)) ([b08a197](https://github.com/infinidysk/infinidysk/commit/b08a1979d498fdd770d72ec223e673a9e2e6d6b5))
* **import:** report what a Decypharr library can migrate to infinidysk ([#2203](https://github.com/infinidysk/infinidysk/issues/2203)) ([d2dcbc0](https://github.com/infinidysk/infinidysk/commit/d2dcbc0ad1dc1622ccd79e19618625663e733306))
* **import:** verify playback and seeking for Decypharr files ([#2209](https://github.com/infinidysk/infinidysk/issues/2209)) ([94c3d66](https://github.com/infinidysk/infinidysk/commit/94c3d66f27d20ef89fe2c85675a1a2d7fd4cae82))
* **sab:** restore server_stats and warnings modes in the SABnzbd API ([#2199](https://github.com/infinidysk/infinidysk/issues/2199)) ([ec1d454](https://github.com/infinidysk/infinidysk/commit/ec1d454ab1b41e8a090a6791a41b35bc4f313ff8))
* **stream:** pin files to the disk cache for local playback ([#2212](https://github.com/infinidysk/infinidysk/issues/2212)) ([ec4eea6](https://github.com/infinidysk/infinidysk/commit/ec4eea6571d95763dc86981244a7695bb7ce3a0e))


### Bug Fixes

* **db:** prevent intermittent file deletion failures on SQLite ([#2226](https://github.com/infinidysk/infinidysk/issues/2226)) ([a6bb523](https://github.com/infinidysk/infinidysk/commit/a6bb523275a2bee4c1de69df9212544336e9217b))
* **health:** keep accepted Arr replacements in history after playback reports damage ([#2225](https://github.com/infinidysk/infinidysk/issues/2225)) ([b12b8ad](https://github.com/infinidysk/infinidysk/commit/b12b8ad2860468669d7d9a022a6723681eea1cfa))
* **health:** keep broken Sportarr downloads for manual action ([#2206](https://github.com/infinidysk/infinidysk/issues/2206)) ([77b5d0b](https://github.com/infinidysk/infinidysk/commit/77b5d0b49adb8012dbba11bfaa46a9f4ef1b580b))
* **health:** keep files available between playback requests ([#2230](https://github.com/infinidysk/infinidysk/issues/2230)) ([be73ce7](https://github.com/infinidysk/infinidysk/commit/be73ce7a2257098abe962e3641244076825ee638))
* **health:** keep playback damage visible when a health check finishes late ([#2217](https://github.com/infinidysk/infinidysk/issues/2217)) ([b57765a](https://github.com/infinidysk/infinidysk/commit/b57765aa3535d325b0d86d88c1a52740ee201959))
* **health:** report PAR2 size refusals before discovery ([#2231](https://github.com/infinidysk/infinidysk/issues/2231)) ([c97d99e](https://github.com/infinidysk/infinidysk/commit/c97d99e09e7ae2e7d45654c0e918a6852746dc6c))
* **import:** correct Decypharr migration readiness counts ([#2205](https://github.com/infinidysk/infinidysk/issues/2205)) ([9a024fa](https://github.com/infinidysk/infinidysk/commit/9a024fa112874b06489132921a562132d1bc4fa3))
* **import:** correct playback and seeking for Decypharr files with varying article sizes ([#2211](https://github.com/infinidysk/infinidysk/issues/2211)) ([898251d](https://github.com/infinidysk/infinidysk/commit/898251d4bfe5986e7b813ceca12b742f2150c193))
* **import:** protect symlinks and STRM files when library conversion is interrupted ([#2219](https://github.com/infinidysk/infinidysk/issues/2219)) ([c6a77cd](https://github.com/infinidysk/infinidysk/commit/c6a77cdf9448baaf358c8ccd9e535bf7bb69cfc6))
* **import:** restrict the handoff job backfill to completed C# imports ([#2229](https://github.com/infinidysk/infinidysk/issues/2229)) ([de884a3](https://github.com/infinidysk/infinidysk/commit/de884a3a6d19fb6b72db4aca08c164d45b87db52))
* **metrics:** keep remove-unread observation window across updates during WebDAV playback ([#2210](https://github.com/infinidysk/infinidysk/issues/2210)) ([f5c56e3](https://github.com/infinidysk/infinidysk/commit/f5c56e3b5b7abe87155c8c8cfdaccd3819716603))
* **mount:** prevent FUSE startup hangs and recover after busy shutdowns ([#2221](https://github.com/infinidysk/infinidysk/issues/2221)) ([b918199](https://github.com/infinidysk/infinidysk/commit/b918199517f1076701f6b0921a8f9db51b0c1adb))
* **nntp:** stop stalled providers from repeatedly interrupting playback while keeping fallback available ([#2228](https://github.com/infinidysk/infinidysk/issues/2228)) ([4eafe42](https://github.com/infinidysk/infinidysk/commit/4eafe42f39271eb947263685f125ed4239fd1b2b))
* **par2:** free repair space while keeping database rollback available ([#2232](https://github.com/infinidysk/infinidysk/issues/2232)) ([318829c](https://github.com/infinidysk/infinidysk/commit/318829c022cd91851387ee503bac45a3491a55f5))
* **par2:** keep repairs working when FUSE is unavailable ([#2208](https://github.com/infinidysk/infinidysk/issues/2208)) ([aac3f59](https://github.com/infinidysk/infinidysk/commit/aac3f59c5c2978e664d7df9d2e023cd57f84260e))
* **par2:** read rollback patch IDs from SQLite table rows ([#2234](https://github.com/infinidysk/infinidysk/issues/2234)) ([e21dee9](https://github.com/infinidysk/infinidysk/commit/e21dee9c7c02b6399f7b47264ee0302f8fea4610))
* **par2:** stop PAR2 discovery from running out of memory on releases with many recovery volumes ([#2201](https://github.com/infinidysk/infinidysk/issues/2201)) ([1353687](https://github.com/infinidysk/infinidysk/commit/13536870256d69699964503d832c608ca4911251))
* **par2:** stop PAR2 repair from running out of memory during reconstruction ([#2202](https://github.com/infinidysk/infinidysk/issues/2202)) ([50fc0a1](https://github.com/infinidysk/infinidysk/commit/50fc0a1da4dfd9619126c6615d76ffc0d278fb5e))
* **queue:** keep misnamed or obfuscated PAR2 files out of the library ([#2227](https://github.com/infinidysk/infinidysk/issues/2227)) ([ae98092](https://github.com/infinidysk/infinidysk/commit/ae980921fec773b8e058c7fab0fecb2d8dd7b4ac))
* **stream:** prefer ready peers on other backbones for playback hedges ([#2214](https://github.com/infinidysk/infinidysk/issues/2214)) ([53c424d](https://github.com/infinidysk/infinidysk/commit/53c424d0dbb5d0939378bd18211707aa32787332))


### Performance Improvements

* **import:** speed up article checks on large provider pools ([#2215](https://github.com/infinidysk/infinidysk/issues/2215)) ([c4034cd](https://github.com/infinidysk/infinidysk/commit/c4034cd6f8d336a4d739c9e542302fd6c113cff9))
* **stream:** reduce playback stalls when a read-ahead download goes silent ([#2218](https://github.com/infinidysk/infinidysk/issues/2218)) ([12391f3](https://github.com/infinidysk/infinidysk/commit/12391f3e5ea870dbed4d2ea56cfaf0470b4fee91))

## [2.2.0](https://github.com/infinidysk/infinidysk/compare/v2.1.0...v2.2.0) (2026-12-14)


### Features

* **api:** expose memory breakdown in Prometheus metrics and support packs ([#2164](https://github.com/infinidysk/infinidysk/issues/2164)) ([9812d44](https://github.com/infinidysk/infinidysk/commit/9812d44679539939c3595f2936f58b36498da610))
* **import:** import AES-encrypted, nested, and PostgreSQL altmount installs ([#2187](https://github.com/infinidysk/infinidysk/issues/2187)) ([5a8f942](https://github.com/infinidysk/infinidysk/commit/5a8f942cd9ae3ff8527bf01039aa880786dbb451))
* **import:** import altmount libraries, history, and settings into a fresh config ([#2159](https://github.com/infinidysk/infinidysk/issues/2159)) ([b280faf](https://github.com/infinidysk/infinidysk/commit/b280faf68ea49b74a497c8cc2aee6d565eecad94))
* **import:** keep existing altmount symlinks and STRM links playing after migration ([#2171](https://github.com/infinidysk/infinidysk/issues/2171)) ([9c70554](https://github.com/infinidysk/infinidysk/commit/9c705546c7138908569e470d2cc403b45d126382))
* **import:** preview what an altmount install would carry over with import-report ([#2145](https://github.com/infinidysk/infinidysk/issues/2145)) ([53db81e](https://github.com/infinidysk/infinidysk/commit/53db81e386abc57ae8ae35d1b60a6bb39ae59c92))
* **import:** rewrite migrated altmount links in place, retire compatibility automatically, and warn on old Arr webhooks ([#2186](https://github.com/infinidysk/infinidysk/issues/2186)) ([f1e0572](https://github.com/infinidysk/infinidysk/commit/f1e0572a2553121366f766cf9bf0d6d71909a24f))
* **mount:** let FUSE clients delete downloads in categories no Arr uses (experiment) ([#2155](https://github.com/infinidysk/infinidysk/issues/2155)) ([5c8cfa3](https://github.com/infinidysk/infinidysk/commit/5c8cfa3d7e10e79e8f9a3b9773be0b692363baac))
* **sab:** answer the SAB API at /sabnzbd/api too ([#2143](https://github.com/infinidysk/infinidysk/issues/2143)) ([23ba5a6](https://github.com/infinidysk/infinidysk/commit/23ba5a62f3c45132f761d6c78ea08603a012dba8))
* **ui:** show what is new after an upgrade ([#2122](https://github.com/infinidysk/infinidysk/issues/2122)) ([faa3ba8](https://github.com/infinidysk/infinidysk/commit/faa3ba8f99fce9dce8d9addf32c613989be5dae6))
* **webdav:** delete downloads in categories no Arr uses from a file manager (experiment) ([#2144](https://github.com/infinidysk/infinidysk/issues/2144)) ([a9c4709](https://github.com/infinidysk/infinidysk/commit/a9c4709436ef17a580b92c6e99bf2b507d51e7f0))


### Bug Fixes

* **archive:** malformed 7z headers can no longer allocate unbounded memory ([#2173](https://github.com/infinidysk/infinidysk/issues/2173)) ([c9ce74c](https://github.com/infinidysk/infinidysk/commit/c9ce74ccfd19ed7f62cdd12252f9e20c5d59f6dc))
* **archive:** stop 7-byte 7z integers from shifting past u8 width ([#2177](https://github.com/infinidysk/infinidysk/issues/2177)) ([38edc13](https://github.com/infinidysk/infinidysk/commit/38edc1345c4ed25bea1abba7a797791b24b8010a))
* **db:** release transaction locks before returning when a database update is skipped ([#2198](https://github.com/infinidysk/infinidysk/issues/2198)) ([6707108](https://github.com/infinidysk/infinidysk/commit/6707108fd3b75880cf17b8d0545c8a498afd471f))
* **deps:** Bump rcgen ([#2129](https://github.com/infinidysk/infinidysk/issues/2129)) ([484fb9b](https://github.com/infinidysk/infinidysk/commit/484fb9b479fd80184fbd0f7d738efe5db0e72fa4))
* **deps:** Bump serde_json ([#2161](https://github.com/infinidysk/infinidysk/issues/2161)) ([4047749](https://github.com/infinidysk/infinidysk/commit/4047749eea8709bb75f0137015421baa421555f0))
* **deps:** Bump the cargo-minor-patch group across 1 directory with 5 updates ([#2197](https://github.com/infinidysk/infinidysk/issues/2197)) ([fc7afd1](https://github.com/infinidysk/infinidysk/commit/fc7afd1adf455dd9ebf980fc947369c004424b50))
* **deps:** Bump the cargo-minor-patch group with 3 updates ([#2180](https://github.com/infinidysk/infinidysk/issues/2180)) ([2ec5abe](https://github.com/infinidysk/infinidysk/commit/2ec5abe8cbc14e8039ef5dfb7ab779ad6d731975))
* **deps:** Bump the npm-minor-patch group in /ui with 4 updates ([#2128](https://github.com/infinidysk/infinidysk/issues/2128)) ([a5fb4db](https://github.com/infinidysk/infinidysk/commit/a5fb4db8aa8caeba2b0fec8be4bff1eb81b1b2b7))
* **deps:** Bump the npm-minor-patch group in /ui with 4 updates ([#2160](https://github.com/infinidysk/infinidysk/issues/2160)) ([3f0da05](https://github.com/infinidysk/infinidysk/commit/3f0da057a861b9eba7f75294b16b909efad47df4))
* **deps:** Bump the npm-minor-patch group in /ui with 4 updates ([#2169](https://github.com/infinidysk/infinidysk/issues/2169)) ([5b67453](https://github.com/infinidysk/infinidysk/commit/5b6745392d0e6b63e6f768c2859c513bdeda9cbc))
* **deps:** Bump the npm-minor-patch group in /ui with 4 updates ([#2190](https://github.com/infinidysk/infinidysk/issues/2190)) ([606ff45](https://github.com/infinidysk/infinidysk/commit/606ff458f2232242fff5536a99e719ba344c8e65))
* **health:** check MP4 container structure for files stored in encrypted archive slices ([#2157](https://github.com/infinidysk/infinidysk/issues/2157)) ([750515b](https://github.com/infinidysk/infinidysk/commit/750515bc1dd6ea7d2954636a4621e8d7f5c489a2))
* **import:** reassigning a file in Sonarr or Radarr no longer breaks its symlink ([#2125](https://github.com/infinidysk/infinidysk/issues/2125)) ([9501845](https://github.com/infinidysk/infinidysk/commit/9501845cacbc8a650853f50700077a64e727b9a5))
* **mount:** update infinidysk-fuse to 0.13.0 and retry busy unmounts ([#2170](https://github.com/infinidysk/infinidysk/issues/2170)) ([8638eee](https://github.com/infinidysk/infinidysk/commit/8638eeeeff37d73e8c172546d984184b8489ce38)), closes [#2156](https://github.com/infinidysk/infinidysk/issues/2156)
* **nntp:** fail over faster when a provider stops answering ([#2132](https://github.com/infinidysk/infinidysk/issues/2132)) ([5ab8127](https://github.com/infinidysk/infinidysk/commit/5ab8127bc629eb2d3acc96b3fc7769dc93b40f89))
* **nntp:** hitting one provider's quota no longer stalls missing articles on other providers ([#2158](https://github.com/infinidysk/infinidysk/issues/2158)) ([5d0f4ce](https://github.com/infinidysk/infinidysk/commit/5d0f4cea05da7c8d89d1d26bfadb1dcc6be2e326))
* **par2:** malformed PAR2 files can no longer cause quadratic CPU spikes ([#2174](https://github.com/infinidysk/infinidysk/issues/2174)) ([73c18dc](https://github.com/infinidysk/infinidysk/commit/73c18dc0865aa1534194906c66e73c80165c9cae))
* **queue:** long filenames that truncate to Windows reserved names are prefixed safely ([#2172](https://github.com/infinidysk/infinidysk/issues/2172)) ([a8cfeb8](https://github.com/infinidysk/infinidysk/commit/a8cfeb89d22dc4450a60d63ed86a49fc221173f7))
* **stream:** recover quickly when a provider goes silent mid-article ([#2140](https://github.com/infinidysk/infinidysk/issues/2140)) ([57ada31](https://github.com/infinidysk/infinidysk/commit/57ada318415bedb5b5fe078680546ad91bbf6197))
* **stream:** seeks and new streams no longer wait behind another stream's read-ahead ([#2138](https://github.com/infinidysk/infinidysk/issues/2138)) ([d0a19e7](https://github.com/infinidysk/infinidysk/commit/d0a19e7a83c4ffa9f837e554e230860c5c56a6de))


### Performance Improvements

* **nntp:** keep playback smooth when one provider connection stalls or hangs ([#2137](https://github.com/infinidysk/infinidysk/issues/2137)) ([6a61164](https://github.com/infinidysk/infinidysk/commit/6a611643bb15ef32527e612bf5e17426f91a8e60))
* **nntp:** reduce TLS download CPU and speed up first-chunk reads ([#2136](https://github.com/infinidysk/infinidysk/issues/2136)) ([f051789](https://github.com/infinidysk/infinidysk/commit/f051789b20561458e679670fae73803ab5627b91))
* reduce idle memory retention and warn when memory limits are too tight ([#2165](https://github.com/infinidysk/infinidysk/issues/2165)) ([c2b4b93](https://github.com/infinidysk/infinidysk/commit/c2b4b936b1e0635d0b9c02a85d8f5d12f9a5a1fe))
* **stream:** recover playback startup latency and lower CPU usage on real Usenet providers ([#2163](https://github.com/infinidysk/infinidysk/issues/2163)) ([507c356](https://github.com/infinidysk/infinidysk/commit/507c356459349fb026b35ba6b09e5c83d3923dd7))
* **stream:** rescue stalled playback faster without wasting duplicate downloads on slow providers ([#2139](https://github.com/infinidysk/infinidysk/issues/2139)) ([eaa3ca0](https://github.com/infinidysk/infinidysk/commit/eaa3ca05ca8963b69644d77ab77c2c658e02086b))
* **stream:** speed up playback seeks and startup under prefetch load ([#2141](https://github.com/infinidysk/infinidysk/issues/2141)) ([6d873df](https://github.com/infinidysk/infinidysk/commit/6d873dfbfffa7bb703aff3c77dbd2a90b43bf218))
* **webdav:** reduce CPU usage when streaming archives and encrypted files ([#2135](https://github.com/infinidysk/infinidysk/issues/2135)) ([a6bd6a0](https://github.com/infinidysk/infinidysk/commit/a6bd6a0e326d74ec2d9ae2b4423de686eb871b24))


### Build System

* **yenc:** replace rapidyenc with simd-yenc and remove CMake ([#1976](https://github.com/infinidysk/infinidysk/issues/1976)) ([d3c1035](https://github.com/infinidysk/infinidysk/commit/d3c10356b333e8b24cda7dec44220ef2020ac2e2))

## [2.1.0](https://github.com/infinidysk/infinidysk/compare/v2.0.0...v2.1.0) (2026-12-06)


### Features

* **api:** find the admin API reference from Settings, with an optional API browser ([#2089](https://github.com/infinidysk/infinidysk/issues/2089)) ([c5f02f7](https://github.com/infinidysk/infinidysk/commit/c5f02f75ff498819f275c738c327f134386cb437))
* **api:** the admin API tells how each install gets a newer version ([#2085](https://github.com/infinidysk/infinidysk/issues/2085)) ([91a3996](https://github.com/infinidysk/infinidysk/commit/91a399695ae89f7ed20d572235f754be842ab657))
* **health:** stop repeated automatic replacements of the same episode or movie, and show whether a replacement passed its health check ([#2019](https://github.com/infinidysk/infinidysk/issues/2019)) ([28f4954](https://github.com/infinidysk/infinidysk/commit/28f4954798769cea31e3ee2e1fecb12fbbdec186))
* **nntp:** route every Usenet provider connection through an optional SOCKS5 proxy ([#2021](https://github.com/infinidysk/infinidysk/issues/2021)) ([7e1053a](https://github.com/infinidysk/infinidysk/commit/7e1053af7f49b506907ba36b772eaab3221bf80e))
* **queue:** add a maintenance job to remove unread downloads in unowned categories ([#2056](https://github.com/infinidysk/infinidysk/issues/2056)) ([b4c7688](https://github.com/infinidysk/infinidysk/commit/b4c7688ff85aaf06302b1898711598d3ef5f4fb0))
* **queue:** stored RAR volumes inside an encrypted 7z now import as one playable video ([#2069](https://github.com/infinidysk/infinidysk/issues/2069)) ([869d238](https://github.com/infinidysk/infinidysk/commit/869d2386525b3c3f9c03571225ed34e59f8042c7))
* **sab:** the API browser documents the SABnzbd API ([#2090](https://github.com/infinidysk/infinidysk/issues/2090)) ([36ffb26](https://github.com/infinidysk/infinidysk/commit/36ffb263c25391909e557e46851fce931fcc3d5e))
* **ui:** add English (Straya), an opt-in joke language ([#2113](https://github.com/infinidysk/infinidysk/issues/2113)) ([fbe6d2b](https://github.com/infinidysk/infinidysk/commit/fbe6d2b474b118bbb5deae9c7aaa5414ca85f9dc)), closes [#2049](https://github.com/infinidysk/infinidysk/issues/2049)
* **ui:** archive installs can update from the System page ([#2091](https://github.com/infinidysk/infinidysk/issues/2091)) ([efaee23](https://github.com/infinidysk/infinidysk/commit/efaee2387a53e76bd7b5e20f41589f1e89fe2170))
* **ui:** remove files and whole folders straight from the Explorer row menu ([#2014](https://github.com/infinidysk/infinidysk/issues/2014)) ([e934376](https://github.com/infinidysk/infinidysk/commit/e93437634a6e6c75d7629dd2080669aa74da2036))
* **ui:** the admin UI is available in German, with a language choice in the account menu ([#2109](https://github.com/infinidysk/infinidysk/issues/2109)) ([52ac9c0](https://github.com/infinidysk/infinidysk/commit/52ac9c0269dcdb28d2d58e16134e28c1492da100))


### Bug Fixes

* **api:** say that the previous version was put back by hand after a failed update ([#2097](https://github.com/infinidysk/infinidysk/issues/2097)) ([e4a6cfb](https://github.com/infinidysk/infinidysk/commit/e4a6cfbcfd6b5b0ed098f029e156a804c3f65e08))
* **api:** support bundles no longer leak API keys spelled with a hyphen or other common names ([#2003](https://github.com/infinidysk/infinidysk/issues/2003)) ([3ff7678](https://github.com/infinidysk/infinidysk/commit/3ff76785f5d14d252e0dd95ba8764c9c3f7af6b9))
* **arr:** a season pack at the end of a very long Arr queue is no longer judged on part of its episodes ([#2032](https://github.com/infinidysk/infinidysk/issues/2032)) ([9058550](https://github.com/infinidysk/infinidysk/commit/9058550e8af2cc641c5bbcc47c1aefe16c7e4bce))
* **arr:** show when an Arr queue is too long to read in full ([#2031](https://github.com/infinidysk/infinidysk/issues/2031)) ([5064137](https://github.com/infinidysk/infinidysk/commit/5064137acd4384d818e2bf7e710cf4e846fc66f1))
* **auth:** repeated wrong passwords now slow down sign-in from that client ([#2001](https://github.com/infinidysk/infinidysk/issues/2001)) ([071aca7](https://github.com/infinidysk/infinidysk/commit/071aca7036623640fc67d7fcbb8deb76850fdd97))
* **db:** a download that returns to history while remove unlinked files runs is kept on PostgreSQL ([#2017](https://github.com/infinidysk/infinidysk/issues/2017)) ([c43d1d4](https://github.com/infinidysk/infinidysk/commit/c43d1d4bc9861094bd7b7eca737cf98fa70655c2))
* **db:** fold names in Rust for searches and sibling-name checks ([#2010](https://github.com/infinidysk/infinidysk/issues/2010)) ([aa4946b](https://github.com/infinidysk/infinidysk/commit/aa4946b083409f2b1eaec08823fba176fce452ad))
* **db:** keep PostgreSQL passwords out of error messages ([#2064](https://github.com/infinidysk/infinidysk/issues/2064)) ([157bf2b](https://github.com/infinidysk/infinidysk/commit/157bf2bc3817d756826ae6e4352d0e9f3f33db5a))
* **db:** no SQLite WAL file is left behind after shutdown or a failed database open ([#2078](https://github.com/infinidysk/infinidysk/issues/2078)) ([1631e7d](https://github.com/infinidysk/infinidysk/commit/1631e7d0d8c4256cf131d307923da7668577a326))
* **deps:** Bump cross-spawn from 7.0.6 to 7.1.2 in /ui ([#2046](https://github.com/infinidysk/infinidysk/issues/2046)) ([72fae40](https://github.com/infinidysk/infinidysk/commit/72fae40e8f1cae83917e12e6c00a955a1c473dad))
* **deps:** Bump encoding_rs ([#2052](https://github.com/infinidysk/infinidysk/issues/2052)) ([4ce1b8f](https://github.com/infinidysk/infinidysk/commit/4ce1b8fbd36b474590967c7b921611996a7982b9))
* **deps:** Bump ipnet ([#2041](https://github.com/infinidysk/infinidysk/issues/2041)) ([c886451](https://github.com/infinidysk/infinidysk/commit/c88645166fd1cc5cff4f0b53dbf8591f27f26e7e))
* **deps:** Bump lucide-react in /ui in the npm-minor-patch group ([#2039](https://github.com/infinidysk/infinidysk/issues/2039)) ([fd49b76](https://github.com/infinidysk/infinidysk/commit/fd49b76ed608dcd2843216c25929f1b5ab5c2e82))
* **deps:** Bump minimatch from 11.0.9 to 11.0.10 in /ui ([#2100](https://github.com/infinidysk/infinidysk/issues/2100)) ([9412056](https://github.com/infinidysk/infinidysk/commit/9412056c6686c0643f8f4ddba53f507fab45e79a))
* **deps:** Bump the cargo-minor-patch group with 2 updates ([#2099](https://github.com/infinidysk/infinidysk/issues/2099)) ([04cbd1a](https://github.com/infinidysk/infinidysk/commit/04cbd1ab34497edb31198c458b175816506c07b5))
* **deps:** Bump the npm-minor-patch group in /ui with 4 updates ([#2111](https://github.com/infinidysk/infinidysk/issues/2111)) ([07c493c](https://github.com/infinidysk/infinidysk/commit/07c493cc42a0b84563e90534c7a04a161f8b3e36))
* **deps:** update infinidysk-fuse to 0.12.0 ([#2020](https://github.com/infinidysk/infinidysk/issues/2020)) ([2624fee](https://github.com/infinidysk/infinidysk/commit/2624feeb730553f3a3a83fd5ed1b0fa77b7b161c))
* **deps:** update pin-project-lite to 0.2.19 ([#2059](https://github.com/infinidysk/infinidysk/issues/2059)) ([149dff1](https://github.com/infinidysk/infinidysk/commit/149dff1de4bef44a949f0bfecddbb797d72da9b5))
* **docker:** copy vendored crates before cargo chef cook ([#2103](https://github.com/infinidysk/infinidysk/issues/2103)) ([b3e6e79](https://github.com/infinidysk/infinidysk/commit/b3e6e79d43cb0682b2351b97a99a4f02df7b95a3))
* **docker:** preserve the v prefix on rolling release tags ([#2045](https://github.com/infinidysk/infinidysk/issues/2045)) ([5c4b74b](https://github.com/infinidysk/infinidysk/commit/5c4b74b6ad4c3939f6ab19e8b538d94a283e8295))
* **health:** a playback problem no longer erases damage a health check had just recorded ([#2023](https://github.com/infinidysk/infinidysk/issues/2023)) ([55c3ff3](https://github.com/infinidysk/infinidysk/commit/55c3ff34912149ff2f7e6ae0f954ed7499fa023c))
* **health:** a restart no longer blocklists a repair's release again in its Arr ([#2007](https://github.com/infinidysk/infinidysk/issues/2007)) ([635bd8a](https://github.com/infinidysk/infinidysk/commit/635bd8aec0cf575db369807b377388d93e81cfc7))
* **health:** check suspect files before new imports once confirmation is due ([#2012](https://github.com/infinidysk/infinidysk/issues/2012)) ([b42615e](https://github.com/infinidysk/infinidysk/commit/b42615ed372439be8da49bd6bc9787a64a2678cb))
* **import:** a hung library mount no longer stops Arrs from adding downloads ([#2029](https://github.com/infinidysk/infinidysk/issues/2029)) ([e07e61f](https://github.com/infinidysk/infinidysk/commit/e07e61fc97abaf38d5480c401092e5234ad233b4))
* **import:** installs upgraded from 1.x no longer lose library links to files the import skipped ([#2011](https://github.com/infinidysk/infinidysk/issues/2011)) ([70764e4](https://github.com/infinidysk/infinidysk/commit/70764e49765a99e15cd10c410f3449886e107428))
* **import:** STRM files carried over from 1.x are cleaned up with their download history ([#2004](https://github.com/infinidysk/infinidysk/issues/2004)) ([968cc07](https://github.com/infinidysk/infinidysk/commit/968cc07d8b1857caba408104dd221babaaf52c96))
* **import:** the dead link review no longer ends early or removes a link you did not confirm ([#2048](https://github.com/infinidysk/infinidysk/issues/2048)) ([32c03a1](https://github.com/infinidysk/infinidysk/commit/32c03a1faa9978744b476e45e617194d92c01a07))
* **mount:** the mount background request setting now applies in rootless containers and from the first read ([#2030](https://github.com/infinidysk/infinidysk/issues/2030)) ([7559656](https://github.com/infinidysk/infinidysk/commit/755965647366c4c05eeff14b5ae4b9ea4c06d51b))
* **mount:** warn about a private parent mount on Kubernetes and other containers ([#2027](https://github.com/infinidysk/infinidysk/issues/2027)) ([e119eed](https://github.com/infinidysk/infinidysk/commit/e119eed1837fb680ab5fd4755c26f3fde235b44e))
* **nntp:** a provider connection that falls out of step no longer serves the wrong article ([#2079](https://github.com/infinidysk/infinidysk/issues/2079)) ([915425a](https://github.com/infinidysk/infinidysk/commit/915425a0123b72cceb1fb24bc2e5d021e098d977))
* **nntp:** a provider that rejects the login pauses and retries on its own, with a retry button ([#2080](https://github.com/infinidysk/infinidysk/issues/2080)) ([22f38a2](https://github.com/infinidysk/infinidysk/commit/22f38a224acc5187e8348e975982bbbd65776a6f))
* **queue:** an import stuck on hung provider requests is retried even with a small connection limit ([#2009](https://github.com/infinidysk/infinidysk/issues/2009)) ([bfca460](https://github.com/infinidysk/infinidysk/commit/bfca4607799ce5efde8d083159a743faecf4e402))
* **queue:** an NZB that lists the same article twice and lacks another no longer imports as complete ([#2093](https://github.com/infinidysk/infinidysk/issues/2093)) ([217840d](https://github.com/infinidysk/infinidysk/commit/217840d7f9418c481aa43478ecb58a32c4872ca6))
* **queue:** an NZB with a duplicate article listed early now imports ([#2025](https://github.com/infinidysk/infinidysk/issues/2025)) ([a1c70f0](https://github.com/infinidysk/infinidysk/commit/a1c70f05e26c094446000c2ecef7fc5a525b635d))
* **queue:** bzip2-compressed and UTF-16 NZBs now import instead of failing ([#2024](https://github.com/infinidysk/infinidysk/issues/2024)) ([694c0e2](https://github.com/infinidysk/infinidysk/commit/694c0e275bb8ba6e86b648f45d76645ff6cbff14))
* **queue:** deleting a job that is downloading stops it right away ([#2005](https://github.com/infinidysk/infinidysk/issues/2005)) ([5df2810](https://github.com/infinidysk/infinidysk/commit/5df2810b09e46b9c3889e9425decd3d01a8b5661))
* **queue:** RAR sets whose file name changes after the first volume now import instead of failing with "RAR volumes are missing" ([#2084](https://github.com/infinidysk/infinidysk/issues/2084)) ([7423799](https://github.com/infinidysk/infinidysk/commit/7423799f4f448bd5fab8976d4c742eef5d663e39))
* remove unlinked files no longer deletes a file after one run that could not see its link ([#2015](https://github.com/infinidysk/infinidysk/issues/2015)) ([f6caee4](https://github.com/infinidysk/infinidysk/commit/f6caee4cb8e1df87d2402141584c3693ff984504))
* remove unlinked files waits for review when part of the library looks out of view ([#2016](https://github.com/infinidysk/infinidysk/issues/2016)) ([f0ff5ca](https://github.com/infinidysk/infinidysk/commit/f0ff5cadcfe855a383a469ec725e99460a65de15))
* **sab:** jobs added by URL take the indexer's NZB name instead of a time-based name ([#2028](https://github.com/infinidysk/infinidysk/issues/2028)) ([d8a24e3](https://github.com/infinidysk/infinidysk/commit/d8a24e338f3c40e1b42cfce2c0cd796f78bdb3ac))
* **sab:** support nested playback files and unread cleanup in shared categories ([#2094](https://github.com/infinidysk/infinidysk/issues/2094)) ([4022baf](https://github.com/infinidysk/infinidysk/commit/4022baf670e09235170dda0b483fc3fb985c53bb))
* **stream:** validate article placement using decoded length ([#2057](https://github.com/infinidysk/infinidysk/issues/2057)) ([6112597](https://github.com/infinidysk/infinidysk/commit/611259783ea8e4e35b4e490c1d22b27869d0cea2))
* **ui:** add German text for the Explorer file counts and the language error ([#2114](https://github.com/infinidysk/infinidysk/issues/2114)) ([db34a3c](https://github.com/infinidysk/infinidysk/commit/db34a3c37ff18087d0bfbfd30c0a1837c389a524)), closes [#2049](https://github.com/infinidysk/infinidysk/issues/2049)
* **ui:** amber warning icons, phone layouts, file details in a side sheet and clearer login errors ([#2081](https://github.com/infinidysk/infinidysk/issues/2081)) ([199fc0d](https://github.com/infinidysk/infinidysk/commit/199fc0d10235c1833b5e78e268e22f20e62cd482))
* **ui:** counts of 1,000 and more show digit grouping on every page ([#2101](https://github.com/infinidysk/infinidysk/issues/2101)) ([7a93a77](https://github.com/infinidysk/infinidysk/commit/7a93a778d8cf5b7cea899390848be8f39d9dc1d3))
* **ui:** German wording review ([#2121](https://github.com/infinidysk/infinidysk/issues/2121)) ([9ee0cfa](https://github.com/infinidysk/infinidysk/commit/9ee0cfaf358f176064086ba83bc524a3e62132e7))
* **ui:** keep Explorer file details readable on narrow screens ([#2013](https://github.com/infinidysk/infinidysk/issues/2013)) ([15e4066](https://github.com/infinidysk/infinidysk/commit/15e4066b02b2f6943f3f0499d4c5d73ca129b5a6))
* **ui:** pick the folder plural on its own in Explorer counts ([#2110](https://github.com/infinidysk/infinidysk/issues/2110)) ([111bc5f](https://github.com/infinidysk/infinidysk/commit/111bc5fd5ba49192953051b386effea69da8d85d)), closes [#2049](https://github.com/infinidysk/infinidysk/issues/2049)
* **ui:** provider speed tests report the full speed the provider delivered ([#2063](https://github.com/infinidysk/infinidysk/issues/2063)) ([466c477](https://github.com/infinidysk/infinidysk/commit/466c4770953ff327ac84cd0153a20696ced8e209))
* **ui:** say which downloads a confirmed unread cleanup dry run removes ([#2116](https://github.com/infinidysk/infinidysk/issues/2116)) ([e21e684](https://github.com/infinidysk/infinidysk/commit/e21e68487cc49461c878d546647b8bf9f73a1c6a))
* **ui:** the Health page shows how many files need action, pages through all of them and updates as files change ([#2095](https://github.com/infinidysk/infinidysk/issues/2095)) ([ad1cbe0](https://github.com/infinidysk/infinidysk/commit/ad1cbe01ed404b275a5a6c11cedbfbfef7a1b1c2))
* **ui:** the Queue fits phone screens, and the theme and language menu is easier to find ([#2117](https://github.com/infinidysk/infinidysk/issues/2117)) ([5dfec5c](https://github.com/infinidysk/infinidysk/commit/5dfec5c1f1f23f9c96ec880bc97d406defa4de91))
* **webdav:** a restart no longer loses the count of STRM files still using the 1.x link form ([#2006](https://github.com/infinidysk/infinidysk/issues/2006)) ([5cfaf14](https://github.com/infinidysk/infinidysk/commit/5cfaf14df157e3d275a9ff1cb32939967478a50c))
* **webdav:** links an Arr deleted from completed downloads no longer come back during a long import ([#2008](https://github.com/infinidysk/infinidysk/issues/2008)) ([12d00e0](https://github.com/infinidysk/infinidysk/commit/12d00e040045482c3f7c13d09e0af2dd52f082b2))


### Performance Improvements

* **queue:** borrow segment IDs during import checks ([#2058](https://github.com/infinidysk/infinidysk/issues/2058)) ([462b0d0](https://github.com/infinidysk/infinidysk/commit/462b0d02ac32828264b90ee27d6644ff5fa88703))
* **queue:** importing a release split into many RAR volumes needs less memory ([#2061](https://github.com/infinidysk/infinidysk/issues/2061)) ([7c6c5d7](https://github.com/infinidysk/infinidysk/commit/7c6c5d711a23eb4488c73ae4e6a27a89197894cc))
* **stream:** reading a segment that is still downloading uses less CPU ([#2043](https://github.com/infinidysk/infinidysk/issues/2043)) ([b91be24](https://github.com/infinidysk/infinidysk/commit/b91be24a57b0c1311f86c356ef44bd3cee934b9e))

## [2.0.0](https://github.com/infinidysk/infinidysk/compare/v2.0.0-beta.12...v2.0.0) (2026-12-01)


### Build System

* 2.0.0 is the first stable 2.x release, with latest and 2 image tags ([#2000](https://github.com/infinidysk/infinidysk/issues/2000)) ([9c78d88](https://github.com/infinidysk/infinidysk/commit/9c78d88e2aef085daa8a8a67fabdcef04f9f84ee))

## [2.0.0-beta.12](https://github.com/infinidysk/infinidysk/compare/v2.0.0-beta.11...v2.0.0-beta.12) (2026-11-30)


### ⚠ BREAKING CHANGES

* **api:** startup now fails on unknown INFINIDYSK__ names, out-of-range env values and env list entries without an id. Add a UUID "id" to every entry of INFINIDYSK__PROVIDERS and INFINIDYSK__ARR_INSTANCES.

### Features

* **api:** support full headless deployment ([#1970](https://github.com/infinidysk/infinidysk/issues/1970)) ([12f1dc2](https://github.com/infinidysk/infinidysk/commit/12f1dc2aaa095f88e289d61092dd5f4bf0a3eacf))
* **docker:** let the Helm chart rename its resources and annotate the pod ([#1984](https://github.com/infinidysk/infinidysk/issues/1984)) ([6903fbc](https://github.com/infinidysk/infinidysk/commit/6903fbcdac186c36b99e2b61e95cceadbb99532b))
* **metrics:** log the observed RSS drop for idle memory trims ([#1968](https://github.com/infinidysk/infinidysk/issues/1968)) ([89db517](https://github.com/infinidysk/infinidysk/commit/89db51738ba6517c72f7972fbc3f7d6d68c13008))


### Bug Fixes

* **api:** idle memory trim no longer stays blocked by files that are opened but not read ([#1962](https://github.com/infinidysk/infinidysk/issues/1962)) ([7831229](https://github.com/infinidysk/infinidysk/commit/78312298cf3877bcaaeb9f77c93cc191f29f08e8))
* **deps:** Bump the cargo-minor-patch group with 8 updates ([#1978](https://github.com/infinidysk/infinidysk/issues/1978)) ([b72ffe2](https://github.com/infinidysk/infinidysk/commit/b72ffe2eab9a1001dc80618e33cac9c11ecb36c8))
* **deps:** Bump the npm-minor-patch group in /ui with 6 updates ([#1979](https://github.com/infinidysk/infinidysk/issues/1979)) ([be6c714](https://github.com/infinidysk/infinidysk/commit/be6c714851d2f6fac565b9d5c95be01f2867e877))
* **deps:** update curve25519-dalek to 5.1.0 and sha2 to 0.11.3 ([#1994](https://github.com/infinidysk/infinidysk/issues/1994)) ([e10392e](https://github.com/infinidysk/infinidysk/commit/e10392eb416222ef1b8d334eff4353e167fff0fc))
* **mount:** a replacement container waits for the old one to stop instead of taking over its mount ([#1974](https://github.com/infinidysk/infinidysk/issues/1974)) ([1ff32e8](https://github.com/infinidysk/infinidysk/commit/1ff32e8c03f67c36c90fa562ee7ab46db62b473b))
* **nntp:** a provider that serves another post's article under a segment's id is recognised as a wrong copy ([#1986](https://github.com/infinidysk/infinidysk/issues/1986)) ([6f5d481](https://github.com/infinidysk/infinidysk/commit/6f5d48151fe69b02b580e8fd1a7e185f4a08bd9c))
* **queue:** honor the service umask for completed STRM downloads ([#1975](https://github.com/infinidysk/infinidysk/issues/1975)) ([d10771b](https://github.com/infinidysk/infinidysk/commit/d10771b08e6b18542d2d840d4a84691c0f6b1457))
* **stream:** a segment no longer plays as another post's article when another provider has the right one ([#1987](https://github.com/infinidysk/infinidysk/issues/1987)) ([e733756](https://github.com/infinidysk/infinidysk/commit/e7337567d1607992c39710e342ea4e88ca8fe034))
* **stream:** a wrong article kept in the segment cache is no longer played in place of the right one ([#1988](https://github.com/infinidysk/infinidysk/issues/1988)) ([5ce29fc](https://github.com/infinidysk/infinidysk/commit/5ce29fc6554edc30ba21e230f81b74ced1dd666d))
* **stream:** playback no longer joins two providers' copies of a segment when the first one fails partway ([#1989](https://github.com/infinidysk/infinidysk/issues/1989)) ([311f5d4](https://github.com/infinidysk/infinidysk/commit/311f5d48dd049931c58fe33dcbb3c2533f2d74a6)), closes [#1915](https://github.com/infinidysk/infinidysk/issues/1915)
* **ui:** live data keeps updating behind nginx-style reverse proxies ([#1965](https://github.com/infinidysk/infinidysk/issues/1965)) ([67b02a6](https://github.com/infinidysk/infinidysk/commit/67b02a6ee3c71d6b9ec9bf0f1f4b2902427846ed))
* **webdav:** a paused or stuck player no longer keeps its read open forever ([#1993](https://github.com/infinidysk/infinidysk/issues/1993)) ([98227d8](https://github.com/infinidysk/infinidysk/commit/98227d8bb3e80b3f218eb841e0ce4b9e768e80f7))


### Build System

* **docker:** publish a nightly infinidysk-next image from main ([#1967](https://github.com/infinidysk/infinidysk/issues/1967)) ([29468de](https://github.com/infinidysk/infinidysk/commit/29468de7f1bedeb09b41bb116e8ec85232a91a80))
* **docker:** publish an official Helm chart for Kubernetes installs ([#1972](https://github.com/infinidysk/infinidysk/issues/1972)) ([0e4eca2](https://github.com/infinidysk/infinidysk/commit/0e4eca2392b86d8e02774581839e047bfe0075bf))
* **yenc:** build from source without a git submodule or CMake ([#1973](https://github.com/infinidysk/infinidysk/issues/1973)) ([b200d65](https://github.com/infinidysk/infinidysk/commit/b200d6585cf6e79cc00bd7e5ba8f837d63a7bdf7))

## [2.0.0-beta.11](https://github.com/infinidysk/infinidysk/compare/v2.0.0-beta.10...v2.0.0-beta.11) (2026-11-23)


### Features

* **health:** repair damaged files with PAR2 and show progress ([#1932](https://github.com/infinidysk/infinidysk/issues/1932)) ([f295533](https://github.com/infinidysk/infinidysk/commit/f295533fb7a5913710825e8327226ec4f4d1e9cc))
* **par2:** reconstruct and retain verified repair articles ([#1930](https://github.com/infinidysk/infinidysk/issues/1930)) ([442e586](https://github.com/infinidysk/infinidysk/commit/442e5865234e341165ddd340a26d360fe6061a19))
* **queue:** reconstruct damaged sources and serve repaired bytes ([#1931](https://github.com/infinidysk/infinidysk/issues/1931)) ([f9fa64d](https://github.com/infinidysk/infinidysk/commit/f9fa64d5f3b635a4d0402073f44d9347805b7971))
* **ui:** add dismissible GitHub star notice ([#1944](https://github.com/infinidysk/infinidysk/issues/1944)) ([b808f34](https://github.com/infinidysk/infinidysk/commit/b808f345c625305b978eb4c06492c28253d37251))
* **webdav:** let remote rclone mounts see library changes before their cache expires ([#1946](https://github.com/infinidysk/infinidysk/issues/1946)) ([e86be34](https://github.com/infinidysk/infinidysk/commit/e86be34153418790d540c724a671913b881fb16b))


### Bug Fixes

* **deps:** Bump jiff from 0.2.46 to 1.0.1 ([#1953](https://github.com/infinidysk/infinidysk/issues/1953)) ([d7be5de](https://github.com/infinidysk/infinidysk/commit/d7be5dea9afc974e9e9c07846fe78a6c7a02c0a3))
* **deps:** Bump nix from 0.31.3 to 0.32.0 ([#1945](https://github.com/infinidysk/infinidysk/issues/1945)) ([bfe39f0](https://github.com/infinidysk/infinidysk/commit/bfe39f0315a1dffec0eb521ae0741ba7cc3bdbb9))
* **deps:** Bump the cargo-minor-patch group across 1 directory with 4 updates ([#1941](https://github.com/infinidysk/infinidysk/issues/1941)) ([381efaf](https://github.com/infinidysk/infinidysk/commit/381efaff0df9cc6f4a1dc65503020f20da13a65e))
* **deps:** Bump the cargo-minor-patch group with 3 updates ([#1952](https://github.com/infinidysk/infinidysk/issues/1952)) ([b3c10d0](https://github.com/infinidysk/infinidysk/commit/b3c10d008deba993956cd424621db6548efeede9))
* **deps:** Bump the npm-minor-patch group in /ui with 2 updates ([#1940](https://github.com/infinidysk/infinidysk/issues/1940)) ([2de00c3](https://github.com/infinidysk/infinidysk/commit/2de00c3ec4ebf141ea6c52a77a121f8eb4f1d83f))
* **deps:** Bump the npm-minor-patch group in /ui with 3 updates ([#1950](https://github.com/infinidysk/infinidysk/issues/1950)) ([ceb9ad7](https://github.com/infinidysk/infinidysk/commit/ceb9ad7cbe82d224b285fb31a8eb5083061a36c6))
* **deps:** update libsqlite3-sys and remove its advisory waiver ([#1959](https://github.com/infinidysk/infinidysk/issues/1959)) ([6467f00](https://github.com/infinidysk/infinidysk/commit/6467f002ba063d507d62ca52f873834eeab4042f))
* **health:** stop a backlog of new files from delaying repairs of broken files ([#1938](https://github.com/infinidysk/infinidysk/issues/1938)) ([971099b](https://github.com/infinidysk/infinidysk/commit/971099bc4a0a3f59bb7df883ba6e6dd5a1134add))
* **mount:** use infinidysk-fuse 0.11.0 for bounded unmount ([#1958](https://github.com/infinidysk/infinidysk/issues/1958)) ([2d11474](https://github.com/infinidysk/infinidysk/commit/2d11474b250ea184df7fd7f96d066322a093ac45))
* **nntp:** keep idle provider connections quiet and close them cleanly ([#1961](https://github.com/infinidysk/infinidysk/issues/1961)) ([92545c9](https://github.com/infinidysk/infinidysk/commit/92545c92fbfe89b96f389ecc818084becee45b2f))
* **ui:** summarize Arr queue issues per Arr on the queue page ([#1943](https://github.com/infinidysk/infinidysk/issues/1943)) ([ff8937b](https://github.com/infinidysk/infinidysk/commit/ff8937b7fcf2e9e5b5fd746b182d08b1a117ecb0)), closes [#1928](https://github.com/infinidysk/infinidysk/issues/1928)


### Performance Improvements

* **stream:** let users release unused Linux memory after playback ([#1957](https://github.com/infinidysk/infinidysk/issues/1957)) ([c28389d](https://github.com/infinidysk/infinidysk/commit/c28389d1ff0b14817d376963f4ac43af957870a7))

## [2.0.0-beta.10](https://github.com/infinidysk/infinidysk/compare/v2.0.0-beta.9...v2.0.0-beta.10) (2026-11-17)


### Features

* **mount:** traces and support packs show where playback start-up time goes ([#1923](https://github.com/infinidysk/infinidysk/issues/1923)) ([53ba6cc](https://github.com/infinidysk/infinidysk/commit/53ba6cc5a2b85afa898ae3902f04ce89186c8d22))


### Bug Fixes

* **deps:** Bump the cargo-minor-patch group with 2 updates ([#1922](https://github.com/infinidysk/infinidysk/issues/1922)) ([60f2744](https://github.com/infinidysk/infinidysk/commit/60f274471dded75fe5b62e0f24ef2207031cbb04))
* **deps:** Bump the cargo-minor-patch group with 3 updates ([#1936](https://github.com/infinidysk/infinidysk/issues/1936)) ([1ff92fd](https://github.com/infinidysk/infinidysk/commit/1ff92fd84d54d693856f265b9060861857c5c732))
* **deps:** Bump the npm-minor-patch group in /ui with 6 updates ([#1935](https://github.com/infinidysk/infinidysk/issues/1935)) ([7156d0c](https://github.com/infinidysk/infinidysk/commit/7156d0c6c55947ed0d400e3e40f6571d41ea8887))
* **health:** search again when an accepted replacement fails while hidden ([#1927](https://github.com/infinidysk/infinidysk/issues/1927)) ([b07e7a7](https://github.com/infinidysk/infinidysk/commit/b07e7a79e0de802de92a4e93a776196fb58be4ad)), closes [#1926](https://github.com/infinidysk/infinidysk/issues/1926)
* **health:** skip media analysis requests for deleted files ([#1916](https://github.com/infinidysk/infinidysk/issues/1916)) ([a5b33db](https://github.com/infinidysk/infinidysk/commit/a5b33db6fafd2c34d7f2eca1e9b531b6ce871faa))
* **import:** checking the library no longer freezes the app ([#1934](https://github.com/infinidysk/infinidysk/issues/1934)) ([3f69590](https://github.com/infinidysk/infinidysk/commit/3f6959002ba7619fa2b9d1b4369de30b6f85cd6c))
* **stream:** reuse metadata scan data for library scans and playback ([#1914](https://github.com/infinidysk/infinidysk/issues/1914)) ([a248440](https://github.com/infinidysk/infinidysk/commit/a248440504a84c6d4a8dea2daff074b17320b1fa))

## [2.0.0-beta.9](https://github.com/infinidysk/infinidysk/compare/v2.0.0-beta.8...v2.0.0-beta.9) (2026-11-13)


### ⚠ BREAKING CHANGES

* **health:** health.check_percent no longer controls imports. health.import_check_percent defaults to 5; set it to your previous percentage to retain the same import depth, or to 100 to retain full import checks and the first-check handoff.

### Features

* **api:** inspect what an NZB contains without importing it ([#1904](https://github.com/infinidysk/infinidysk/issues/1904)) ([5a88f28](https://github.com/infinidysk/infinidysk/commit/5a88f28ac26fbee8659e20fd3af1e8fbcf21db2d))
* **api:** report memory.stat kinds, swap, /proc/self/status and raw segment-cache size in live resources ([#1902](https://github.com/infinidysk/infinidysk/issues/1902)) ([d300178](https://github.com/infinidysk/infinidysk/commit/d3001788c30b7b37c088c63a58fde21d6b88a73e))
* **health:** separate the import sample from the health sample ([#1901](https://github.com/infinidysk/infinidysk/issues/1901)) ([27b3a20](https://github.com/infinidysk/infinidysk/commit/27b3a206616b54dafea487b9739170ba5ae8522a)), closes [#1864](https://github.com/infinidysk/infinidysk/issues/1864)


### Bug Fixes

* **health:** forget the streaks of deleted files ([#1905](https://github.com/infinidysk/infinidysk/issues/1905)) ([4e1b17a](https://github.com/infinidysk/infinidysk/commit/4e1b17a50a2325beca21439b8f62af52b7c1564c))
* **mount:** the FUSE mount keeps serving after kernel errors and cleans up when it stops ([#1913](https://github.com/infinidysk/infinidysk/issues/1913)) ([2d28588](https://github.com/infinidysk/infinidysk/commit/2d2858837d778cd524c380cd2f8d964f4d9d8550))
* **nntp:** look up a provider's address once when opening many connections ([#1899](https://github.com/infinidysk/infinidysk/issues/1899)) ([f71df83](https://github.com/infinidysk/infinidysk/commit/f71df8362eb8481acee36d2598e769aeb0c3c1c2))
* **stream:** turning off the memory cache always empties it ([#1906](https://github.com/infinidysk/infinidysk/issues/1906)) ([419024b](https://github.com/infinidysk/infinidysk/commit/419024bc6b9817301c31bbb4cc044d48374dd5ad))


### Performance Improvements

* **health:** probe segments without cloning the file's list ([#1908](https://github.com/infinidysk/infinidysk/issues/1908)) ([72b2118](https://github.com/infinidysk/infinidysk/commit/72b211860c8f76ba4886d22f191c44b83fdbc46e))
* **queue:** take an uploaded NZB without copying it ([#1910](https://github.com/infinidysk/infinidysk/issues/1910)) ([1ebecc8](https://github.com/infinidysk/infinidysk/commit/1ebecc81ec59b44c2e1d3a311cf54ba3ddb3c66e))
* **queue:** use less memory while an NZB with many files imports ([#1907](https://github.com/infinidysk/infinidysk/issues/1907)) ([8833c5d](https://github.com/infinidysk/infinidysk/commit/8833c5dbbb7810b84d38fec349402e71c569dddc))
* **stream:** skip the progress channel of strict reads ([#1909](https://github.com/infinidysk/infinidysk/issues/1909)) ([73258be](https://github.com/infinidysk/infinidysk/commit/73258beec3360e96d76ba476f73d2a68524ffbd2))

## [2.0.0-beta.8](https://github.com/infinidysk/infinidysk/compare/v2.0.0-beta.7...v2.0.0-beta.8) (2026-11-11)


### Features

* **nntp:** 25 more providers to pick from when adding a server ([#1880](https://github.com/infinidysk/infinidysk/issues/1880)) ([0bd13e8](https://github.com/infinidysk/infinidysk/commit/0bd13e84efacfbafafffcf32b34fda42af8a9954))


### Bug Fixes

* **arr:** extend whole-library request timeouts to three minutes ([#1896](https://github.com/infinidysk/infinidysk/issues/1896)) ([6cd716a](https://github.com/infinidysk/infinidysk/commit/6cd716aec53d62b79f1bac4c29c173f648b8cd4a))
* **arr:** treat a connection the Arr drops mid-request as transient ([#1890](https://github.com/infinidysk/infinidysk/issues/1890)) ([766acc2](https://github.com/infinidysk/infinidysk/commit/766acc2d3aecb8a4ca50cc2e8f3654b188cb31b0))
* **nntp:** brief connection failures no longer shrink the provider pool ([#1883](https://github.com/infinidysk/infinidysk/issues/1883)) ([b77a82f](https://github.com/infinidysk/infinidysk/commit/b77a82f78d189065ff6ef8cc638abf291e59723e))
* **nntp:** report stalled provider connections accurately and bound login time ([#1887](https://github.com/infinidysk/infinidysk/issues/1887)) ([d1bb0af](https://github.com/infinidysk/infinidysk/commit/d1bb0afe99bf5a6d9f920e88ac2d8f4a23760e16))
* **nntp:** retry on a new connection when the server ends the session with 400 ([#1889](https://github.com/infinidysk/infinidysk/issues/1889)) ([6874a08](https://github.com/infinidysk/infinidysk/commit/6874a08c44adff6ec2a26e68f786f85366daf387))
* **nntp:** try another provider address when one does not answer ([#1891](https://github.com/infinidysk/infinidysk/issues/1891)) ([4ab40fc](https://github.com/infinidysk/infinidysk/commit/4ab40fcb495c9936bb2b3a3b1e05fefcbc243ce7))
* **nntp:** validate article offsets after the full part header arrives ([#1886](https://github.com/infinidysk/infinidysk/issues/1886)) ([5ac1ab2](https://github.com/infinidysk/infinidysk/commit/5ac1ab2b9c5556b441e7cc117722032016a7a3e2))
* **stream:** fetch a segment again when its read-ahead failed before the reader needed it ([#1888](https://github.com/infinidysk/infinidysk/issues/1888)) ([159efcb](https://github.com/infinidysk/infinidysk/commit/159efcbb1768f0d50e4b06d8e92271314ade8459))
* **ui:** cleanup shows how many empty folders it removed, and cancel stops it ([#1884](https://github.com/infinidysk/infinidysk/issues/1884)) ([6c0f572](https://github.com/infinidysk/infinidysk/commit/6c0f572741163456d5533819e4e8babe87b98fa2))
* **ui:** provider outages show for their full length in every window, including All time ([#1885](https://github.com/infinidysk/infinidysk/issues/1885)) ([ba9fb1a](https://github.com/infinidysk/infinidysk/commit/ba9fb1a2204c7d26c492447a41826ffa49d9540e))
* **webdav:** log why a stream was cut short ([#1892](https://github.com/infinidysk/infinidysk/issues/1892)) ([78ed0b7](https://github.com/infinidysk/infinidysk/commit/78ed0b7c81dcdb8f42d7ba2d87648f8fa8dc3314))


### Performance Improvements

* **webdav:** faster streaming when segments do not line up with response chunks ([#1893](https://github.com/infinidysk/infinidysk/issues/1893)) ([c1f2b40](https://github.com/infinidysk/infinidysk/commit/c1f2b40d2ac4e2f7f3e1f1370221428c1573aacb))


### Reverts

* **webdav:** stream response bytes through the 256 KiB buffer again ([#1895](https://github.com/infinidysk/infinidysk/issues/1895)) ([2aef6a6](https://github.com/infinidysk/infinidysk/commit/2aef6a6bbc590963dc4ece3b45b9c5acc1fb328f))

## [2.0.0-beta.7](https://github.com/infinidysk/infinidysk/compare/v2.0.0-beta.6...v2.0.0-beta.7) (2026-11-10)


### Features

* **queue:** import NZBs that contain another NZB ([#1875](https://github.com/infinidysk/infinidysk/issues/1875)) ([db91586](https://github.com/infinidysk/infinidysk/commit/db915861fa075483721e9cf1fd7ef6983e7016c2))
* **ui:** remind you to remove 1.x data after the upgrade, with its estimated disk usage ([#1876](https://github.com/infinidysk/infinidysk/issues/1876)) ([eebad20](https://github.com/infinidysk/infinidysk/commit/eebad20e14e0e7739a50757a22e68000db5b99da))
* **ui:** the queue no longer shows failed imports older than a day unless you filter for them ([#1865](https://github.com/infinidysk/infinidysk/issues/1865)) ([2db9609](https://github.com/infinidysk/infinidysk/commit/2db96096a071f31edf0ce38ee0be21bd3175b30c))


### Bug Fixes

* **arr:** Radarr and other Arrs save the infinidysk webhook even when they cannot reach it yet ([#1861](https://github.com/infinidysk/infinidysk/issues/1861)) ([e3e0507](https://github.com/infinidysk/infinidysk/commit/e3e0507366d9e17abda275018644d3aa92f069f2))
* **deps:** Bump fuse3 from 0.9.0 to 0.10.0 ([#1873](https://github.com/infinidysk/infinidysk/issues/1873)) ([6ef351a](https://github.com/infinidysk/infinidysk/commit/6ef351a177ab9e950ddaf4e6e8229990c56cdcf5))
* **deps:** Bump the cargo-minor-patch group with 4 updates ([#1872](https://github.com/infinidysk/infinidysk/issues/1872)) ([fc62ad5](https://github.com/infinidysk/infinidysk/commit/fc62ad52f375ac8dd5773a977a171986c66d1cf3))
* **deps:** Bump the npm-minor-patch group in /ui with 4 updates ([#1869](https://github.com/infinidysk/infinidysk/issues/1869)) ([6bb8e3a](https://github.com/infinidysk/infinidysk/commit/6bb8e3a56d213f1a6e0364241e6a7b72b45e1136))
* **health:** hold the write permit only while health work writes ([#1868](https://github.com/infinidysk/infinidysk/issues/1868)) ([07a61e5](https://github.com/infinidysk/infinidysk/commit/07a61e5c2edf9b2009357f587b46fc7c841b1ee5))
* **health:** repairs follow the Arr's own search instead of always waiting two minutes ([#1867](https://github.com/infinidysk/infinidysk/issues/1867)) ([9b6ae7a](https://github.com/infinidysk/infinidysk/commit/9b6ae7a7758499d692d1181573784a83a5c40dec))
* **import:** measure a pending volume when a known size cannot fit its articles ([#1878](https://github.com/infinidysk/infinidysk/issues/1878)) ([180f9ab](https://github.com/infinidysk/infinidysk/commit/180f9abf1eddd581a6257da7a5e8ca021a19ea92))
* **import:** the import report shows progress instead of a silent console ([#1877](https://github.com/infinidysk/infinidysk/issues/1877)) ([b29bc25](https://github.com/infinidysk/infinidysk/commit/b29bc257bd0ecf55b025fc8027f74a4e41e963ea))
* **mount:** distinguish failed tuning writes from external tuning ([#1866](https://github.com/infinidysk/infinidysk/issues/1866)) ([3bee375](https://github.com/infinidysk/infinidysk/commit/3bee3758d2602bc8a003b93298c453550c114883))
* **ui:** clearer status and failure reasons on phones, and a missing-articles rate that reflects playback ([#1874](https://github.com/infinidysk/infinidysk/issues/1874)) ([6b6dcad](https://github.com/infinidysk/infinidysk/commit/6b6dcad9092a08f0a3792e879fd27e6737fd9b7d))

## [2.0.0-beta.6](https://github.com/infinidysk/infinidysk/compare/v2.0.0-beta.5...v2.0.0-beta.6) (2026-11-06)


### Features

* **db:** choose where infinidysk keeps its database and files ([#1858](https://github.com/infinidysk/infinidysk/issues/1858)) ([c1f6f93](https://github.com/infinidysk/infinidysk/commit/c1f6f936462bd2e2a003971ff67c88dd28e331fe))
* **ui:** the Queue link shows when a download needs you in the Arr ([#1849](https://github.com/infinidysk/infinidysk/issues/1849)) ([2c1a095](https://github.com/infinidysk/infinidysk/commit/2c1a0953d2aa2a3c06f1044a8255c07dad959b22))


### Bug Fixes

* **api:** link the update notice to the release notes of the newer tag ([#1860](https://github.com/infinidysk/infinidysk/issues/1860)) ([005812a](https://github.com/infinidysk/infinidysk/commit/005812a4248f4d5685257dd76dbb429181e4aff2))
* **ui:** open tabs no longer flood the server with refreshes during large cleanups ([#1850](https://github.com/infinidysk/infinidysk/issues/1850)) ([ae1b19c](https://github.com/infinidysk/infinidysk/commit/ae1b19ca39a4d3abddc81484a7fadd74177393c5))


### Performance Improvements

* **db:** index the health summary count ([#1851](https://github.com/infinidysk/infinidysk/issues/1851)) ([ca5c4d0](https://github.com/infinidysk/infinidysk/commit/ca5c4d03437eb343890301a542ec8d17d3932675))
* **queue:** imports into large categories no longer read every existing folder ([#1856](https://github.com/infinidysk/infinidysk/issues/1856)) ([3402409](https://github.com/infinidysk/infinidysk/commit/340240947b71cd7f5c99e8fb5fd66dfa8c1b4e88))


### Build System

* publish Linux binary archives with each release ([#1859](https://github.com/infinidysk/infinidysk/issues/1859)) ([cdedc4b](https://github.com/infinidysk/infinidysk/commit/cdedc4b4deb7fef5abed4b15c907cddda8870759))

## [2.0.0-beta.5](https://github.com/infinidysk/infinidysk/compare/v2.0.0-beta.4...v2.0.0-beta.5) (2026-11-06)


### Features

* **api:** better Lidarr support: more audio formats, faster cleanup after album deletes, and a tagging warning ([#1838](https://github.com/infinidysk/infinidysk/issues/1838)) ([e138a06](https://github.com/infinidysk/infinidysk/commit/e138a062aa1df9f9a85a0aaecf532a2e060fbc98))
* **arr:** support Sonarr v5 ([#1833](https://github.com/infinidysk/infinidysk/issues/1833)) ([b743f54](https://github.com/infinidysk/infinidysk/commit/b743f544313a0ad447687c8bcd7a678abab56a63))
* **auth:** show your identity provider's name on the SSO sign-in button ([#1835](https://github.com/infinidysk/infinidysk/issues/1835)) ([1845fe8](https://github.com/infinidysk/infinidysk/commit/1845fe8182b8f084da671ca399a12bff028500d0))
* **mount:** turn off the built-in FUSE mount when you do not need it, without warnings ([#1841](https://github.com/infinidysk/infinidysk/issues/1841)) ([d721677](https://github.com/infinidysk/infinidysk/commit/d721677513bc8f0e23005450114a2a6f93ea7379))


### Bug Fixes

* **db:** cleanup runs on SQLite no longer stop when other work writes to the database ([#1840](https://github.com/infinidysk/infinidysk/issues/1840)) ([6d676ab](https://github.com/infinidysk/infinidysk/commit/6d676ab28a308139bcf8c3d12e3446c91fd11837))
* **db:** failed maintenance runs and API errors now say what the database reported ([#1839](https://github.com/infinidysk/infinidysk/issues/1839)) ([43ac7fd](https://github.com/infinidysk/infinidysk/commit/43ac7fd1f399ef79ae9032c01e4276ef487a3924))
* **deps:** Bump the npm-minor-patch group in /ui with 3 updates ([#1844](https://github.com/infinidysk/infinidysk/issues/1844)) ([ba17029](https://github.com/infinidysk/infinidysk/commit/ba17029c9e28fd63a39ec257dbbed551f71c31cb))
* **health:** broken files from an Arr that cannot repair them are kept for you instead of deleted ([#1837](https://github.com/infinidysk/infinidysk/issues/1837)) ([c3bd0ba](https://github.com/infinidysk/infinidysk/commit/c3bd0baf90b13846da6aca35e26f945b106385e4))

## [2.0.0-beta.4](https://github.com/infinidysk/infinidysk/compare/v2.0.0-beta.3...v2.0.0-beta.4) (2026-11-05)


### ⚠ BREAKING CHANGES

* **api:** infinidysk no longer starts while a Readarr Arr instance is configured. Before upgrading, remove Readarr instances or change them to Chaptarr in Settings > Arr instances. If already upgraded, start the previous version to do so, or override the list with INFINIDYSK__ARR_INSTANCES.

### Features

* **api:** support Chaptarr instead of the abandoned Readarr ([#1827](https://github.com/infinidysk/infinidysk/issues/1827)) ([24e55b5](https://github.com/infinidysk/infinidysk/commit/24e55b51b6843a7df13364c2a310d77cf36a999c))
* **nntp:** add the news-central.giganews.com server to the Giganews profile ([#1824](https://github.com/infinidysk/infinidysk/issues/1824)) ([028d6fb](https://github.com/infinidysk/infinidysk/commit/028d6fb3663d9a266396ecd39cf7cc17e94bb98d))
* **ui:** backups get their own settings page ([#1826](https://github.com/infinidysk/infinidysk/issues/1826)) ([343cd7f](https://github.com/infinidysk/infinidysk/commit/343cd7f3340c5a0b3320cdec91f65c8e6a54d058))


### Bug Fixes

* **health:** a provider outage no longer marks good files as damaged ([#1829](https://github.com/infinidysk/infinidysk/issues/1829)) ([e8963ed](https://github.com/infinidysk/infinidysk/commit/e8963edac9355be750a6073988403993cd3986a9))
* **health:** repairs no longer replace a newer file the Arr imported from another download ([#1832](https://github.com/infinidysk/infinidysk/issues/1832)) ([107cabe](https://github.com/infinidysk/infinidysk/commit/107cabe2704dcb0ad23e703c4a36fc816ed64b57))
* **mount:** keep files referenced by legacy library links ([#1828](https://github.com/infinidysk/infinidysk/issues/1828)) ([4e1c914](https://github.com/infinidysk/infinidysk/commit/4e1c914b7ad927bbf205126199ff9955981ef2bc))
* **ui:** stalls on the overview count only pauses a viewer would notice ([#1830](https://github.com/infinidysk/infinidysk/issues/1830)) ([317497d](https://github.com/infinidysk/infinidysk/commit/317497d5cc93c013315f95b24172db5f271533e5))
* **webdav:** completed downloads no longer reappear right after an Arr import deletes them ([#1821](https://github.com/infinidysk/infinidysk/issues/1821)) ([41fb2f0](https://github.com/infinidysk/infinidysk/commit/41fb2f0d1878b80a2197dafe332e0d7a11a4bdf4))

## [2.0.0-beta.3](https://github.com/infinidysk/infinidysk/compare/v2.0.0-beta.2...v2.0.0-beta.3) (2026-11-05)


### Features

* **auth:** sign in with single sign-on (OIDC), carried over from 1.x ([#1812](https://github.com/infinidysk/infinidysk/issues/1812)) ([4fc3b6a](https://github.com/infinidysk/infinidysk/commit/4fc3b6a4e834c478313466e1af95aa9bbf0b7350))
* **import:** upgrade 1.x installs that keep their data in PostgreSQL ([#1815](https://github.com/infinidysk/infinidysk/issues/1815)) ([6ee6cbf](https://github.com/infinidysk/infinidysk/commit/6ee6cbfc686a4be55d4f04afcc4ce74af634d35a))


### Bug Fixes

* **arr:** skip the automatic-search wait when no release was blocklisted ([#1817](https://github.com/infinidysk/infinidysk/issues/1817)) ([23be919](https://github.com/infinidysk/infinidysk/commit/23be9194448dbb028bee7cb4c21378f2357610c2))
* **ui:** memory overview no longer counts reclaimable kernel cache as app memory ([#1813](https://github.com/infinidysk/infinidysk/issues/1813)) ([d4f5daf](https://github.com/infinidysk/infinidysk/commit/d4f5daf5991447d2726a5b22d9232c5d9c265c94))
* **ui:** season packs no longer repeat the same Arr import message per episode ([#1811](https://github.com/infinidysk/infinidysk/issues/1811)) ([c141857](https://github.com/infinidysk/infinidysk/commit/c1418571699a19c0ac9c60c2b60ba3353aa24c25))

## [2.0.0-beta.2](https://github.com/infinidysk/infinidysk/compare/v2.0.0-beta.1...v2.0.0-beta.2) (2026-11-04)


### Features

* **db:** back up your database nightly and restore it from the Maintenance page ([#1809](https://github.com/infinidysk/infinidysk/issues/1809)) ([0c40be7](https://github.com/infinidysk/infinidysk/commit/0c40be7d06360f75e2bca544b940744212ea6357))
* **db:** move from SQLite to PostgreSQL from the settings page ([#1807](https://github.com/infinidysk/infinidysk/issues/1807)) ([20a87fb](https://github.com/infinidysk/infinidysk/commit/20a87fbbb770026a549acd335c350ce01cb353c6))
* **mount:** read history shows which app started ffmpeg or ffprobe ([#1791](https://github.com/infinidysk/infinidysk/issues/1791)) ([25e114a](https://github.com/infinidysk/infinidysk/commit/25e114ac59e4738f9594a30c4ccb30d98d945817))
* **ui:** overview activity shows download speed by workload as bars ([#1810](https://github.com/infinidysk/infinidysk/issues/1810)) ([dfa8146](https://github.com/infinidysk/infinidysk/commit/dfa81468bc7504bea4c00f7c3f4c3d83849ff93b))


### Bug Fixes

* **api:** an unresponsive STRM folder no longer freezes settings and the SAB API ([#1795](https://github.com/infinidysk/infinidysk/issues/1795)) ([a7eb784](https://github.com/infinidysk/infinidysk/commit/a7eb784e4e39b7db6850817a00bac2ef3b2b1332))
* **api:** Arrs that start after InfiniDysk now connect without a restart ([#1806](https://github.com/infinidysk/infinidysk/issues/1806)) ([ba4972f](https://github.com/infinidysk/infinidysk/commit/ba4972f6a813f765cb49847098e489644735b9d9))
* **archive:** malformed 7z headers can no longer hang or exhaust memory during import ([#1794](https://github.com/infinidysk/infinidysk/issues/1794)) ([7091745](https://github.com/infinidysk/infinidysk/commit/7091745063ffba6feb7826191f9fea16a219be54))
* **arr:** files imported by a second Arr are no longer deleted by cleanup of the first ([#1802](https://github.com/infinidysk/infinidysk/issues/1802)) ([3464a0c](https://github.com/infinidysk/infinidysk/commit/3464a0c14d3f0187e113c962b132e267c42ec5de))
* **import:** migrate large legacy metadata without size-based skips ([#1797](https://github.com/infinidysk/infinidysk/issues/1797)) ([29f8e2f](https://github.com/infinidysk/infinidysk/commit/29f8e2f4b9eb83f4cfc41fc739b1e853321a9534))
* **import:** migration no longer follows symlinks out of the old config folder ([#1796](https://github.com/infinidysk/infinidysk/issues/1796)) ([a877923](https://github.com/infinidysk/infinidysk/commit/a877923a8bb0cbaacf7f71662bd1f8bd4747c6bf))
* **import:** reject Arr paths that climb out of a library folder ([#1800](https://github.com/infinidysk/infinidysk/issues/1800)) ([fe058ed](https://github.com/infinidysk/infinidysk/commit/fe058edfa5dcd20dc2b98ce2bce766d2ba54d053))
* **import:** upgrading from 1.x shows progress while it checks your library instead of looking stuck ([#1799](https://github.com/infinidysk/infinidysk/issues/1799)) ([53bd352](https://github.com/infinidysk/infinidysk/commit/53bd3524485eed2339fe61669eb0985066f356d0))
* **nntp:** fail over on articles that end before their announced size ([#1805](https://github.com/infinidysk/infinidysk/issues/1805)) ([27ce044](https://github.com/infinidysk/infinidysk/commit/27ce0448d4b6a27f4ffe990dadf2b195c29d72e5))
* **par2:** index large PAR2 sets without quadratic lookups ([#1801](https://github.com/infinidysk/infinidysk/issues/1801)) ([8c1fdff](https://github.com/infinidysk/infinidysk/commit/8c1fdff880d8693bb1b4081580587aa209794f67))
* **queue:** bound outstanding import tasks ([#1803](https://github.com/infinidysk/infinidysk/issues/1803)) ([1155315](https://github.com/infinidysk/infinidysk/commit/11553154af8a75c533527c85a6679078115a780c))
* **queue:** limit concurrent archive key derivations ([#1804](https://github.com/infinidysk/infinidysk/issues/1804)) ([6073369](https://github.com/infinidysk/infinidysk/commit/607336974219104987752825e99fd17ba9c6ae4a))
* **queue:** STRM and library files are no longer written through symlinked subfolders ([#1798](https://github.com/infinidysk/infinidysk/issues/1798)) ([b030f90](https://github.com/infinidysk/infinidysk/commit/b030f9001a1bccd85ad223533ee7c6cd10753117))
* **queue:** STRM cleanup and writes no longer follow planted paths out of the STRM folder ([#1793](https://github.com/infinidysk/infinidysk/issues/1793)) ([ce0868e](https://github.com/infinidysk/infinidysk/commit/ce0868e4175c58dba3a9611d462847938482324d))

## [2.0.0-beta.1](https://github.com/infinidysk/infinidysk/compare/v2.0.0-alpha.17...v2.0.0-beta.1) (2026-11-03)

### Beta

* InfiniDysk 2.0 is now in beta. It is a rewrite in Rust: one native binary with the server, the web UI and a built-in FUSE mount. It speaks the same SABnzbd API and serves the same WebDAV paths as 1.x, so Arr apps and media servers see no difference ([What's new in 2.x](https://www.infinidysk.com/v2/whats-new/))
* The image is ghcr.io/infinidysk/infinidysk-next:v2.0.0-beta.1 for Linux x64 and arm64. The edge tag is always the newest 2.x release; there is no latest tag until 2.0.0 ([Run with Docker](https://www.infinidysk.com/v2/install/docker/))

### Upgrading from 1.x

* Moving from 1.x to 2.x is a breaking change with manual steps: copy your config, run the import, and replace the rclone sidecar with the built-in mount. Changing the image name alone is not an upgrade ([Before you upgrade](https://www.infinidysk.com/v2/upgrade/))
* Some 1.x features are not in 2.x yet ([Feature comparison](https://www.infinidysk.com/v2/whats-new/#feature-comparison))
* 1.x continues on the v1 branch with bug fixes only and keeps the ghcr.io/infinidysk/infinidysk image and all its tags ([Looking for 1.x?](https://github.com/infinidysk/infinidysk#looking-for-1x))

### Other changes

* **ui:** update @tanstack/react-query, fast-uri, qs and systeminformation

### Reporting problems

* Open a GitHub issue (the bug form asks which version you run) or ask on Discord ([Reporting a bug](https://www.infinidysk.com/v2/help/reporting/))

## 2.0.0-alpha.17 (2026-11-02)


### Bug Fixes

* **stream:** keep disk cache writes the startup scan used to delete
* **stream:** keep reading the disk cache after its directory link changes
* **stream:** stop a reopened disk cache deleting writes still in progress

## 2.0.0-alpha.16 (2026-11-02)


### Features

* **docker:** containers report healthy only once the mount and database are ready


### Bug Fixes

* **ui:** ignore extension scripts when checking for updates
* **ui:** keep activity visible beside large spikes
* **ui:** keep the read position bar at a fixed width
* **ui:** show playback in green and health checks in blue on the activity graph

## 2.0.0-alpha.15 (2026-11-01)


### Features

* **api:** check provider logins and report each provider's connection state
* **api:** search and filter health and import history
* **health:** repair through Lidarr and Whisparr
* **ui:** explain each health state on the Health page
* **ui:** search and filter import and health history
* **ui:** show which providers serve each read in progress
* **ui:** test provider connections and show their state


### Bug Fixes

* **deps:** bump the cargo-minor-patch group with 3 updates
* **health:** check ebooks instead of ignoring them
* **import:** check imported files with recorded misses right away
* **ui:** align overview read rows and drop the activity chart's y-axis
* **ui:** bigger tap targets for slider thumbs, Advanced settings and inline links
* **ui:** call the stats library card Library and make provider settings a button
* **ui:** clearer provider name and Arr download-client hints
* **ui:** fill the system card grid and give the mount path room on phones
* **ui:** full-width editor sheets on phones and an explicit provider pick
* **ui:** name 1.x STRM links plainly and hide the notice when unused
* **ui:** one split button to start read traces
* **ui:** readable maintenance errors, relative run times and why Run now is off
* **ui:** show a dash for empty explorer cells and explain a missing import time
* **ui:** show provider misses as warnings on stats
* **ui:** show which performance settings the environment sets
* **ui:** stop the update banner from reloading every page
* **ui:** tidy phone layouts on overview, providers and explorer
* **ui:** type delete to run unlinked-file removal by hand

## 2.0.0-alpha.14 (2026-11-01)


### Features

* **ui:** show disk cache use and health on the System page
* **ui:** show release notes from the System page


### Bug Fixes

* **api:** let empty folders of categories no longer offered be removed
* **ui:** color the wordmark on the sign-in and setup screens
* **ui:** keep unsaved settings when saved settings change underneath
* **ui:** reload open tabs onto a new version after an upgrade
* **ui:** show the release folder for obfuscated file names
* **ui:** tuck reader process ids behind an info tip

## 2.0.0-alpha.13 (2026-11-01)


### Features

* **import:** serve upgrade progress while importing C# data


### Bug Fixes

* **api:** check the public image registry for newer releases
* **import:** upgraded installs bring back files with an extra listed article
* **ui:** preserve the app when upgrade status refresh fails


### Performance Improvements

* **import:** reuse matching measured volume geometry

## 2.0.0-alpha.12 (2026-11-01)


### Bug Fixes

* **import:** upgrades carry over archive files with wrong sizes in their posts again
* **import:** upgrades no longer hide a missing article in archive volumes that match an earlier volume's size
* **stream:** hedge pending responses when the preferred provider has spare capacity

## 2.0.0-alpha.11 (2026-10-31)


### Bug Fixes

* **import:** restore more skipped upgrade files and correct log ownership

## 2.0.0-alpha.10 (2026-10-31)


### Features

* **health:** count a 100% import as the first health check
* **import:** note that WebDAV deletes stop working after upgrading from a writable C# setup
* **ui:** explain what the health sample size covers


### Bug Fixes

* **auth:** accept the admin username in any case, as 1.x did
* **queue:** posts with wrong yEnc file sizes now import, and upgrades bring back files they skipped

## 2.0.0-alpha.9 (2026-10-30)


### Features

* **api:** say which setting a validation error is about
* **ui:** add a Stats page and show what needs attention on Overview
* **ui:** color dysk in the sidebar wordmark
* **ui:** edit providers in a side sheet
* **ui:** lay settings out as grouped panels
* **ui:** manage Arr instances in a list and side sheet
* **ui:** merge Admin API and Authentication into Access
* **ui:** move Support to the System page
* **ui:** move the download speed limit to Performance
* **ui:** show connection details on WebDAV, Download client and Mount
* **ui:** split Library settings from Imports
* **ui:** switch experiments on and off in Settings
* **ui:** tidy provider row and header actions


### Bug Fixes

* **archive:** key RAR archives with the first 127 password characters
* **deps:** bump crc32fast
* **stream:** keep win-floor out of analysis reads
* **stream:** stop speculative fetches past bounded read ranges
* **ui:** fit explorer, queue and logs on phones; tidy stats and health empty states
* **ui:** fit tables on phones and follow the design system on queue, explorer, health, system and stats
* **ui:** fix settings copy and placeholders
* **ui:** format sizes the same way on Performance
* **ui:** give icon-only buttons tooltips and specific names
* **ui:** harden settings forms
* **ui:** keep text on the type scale
* **ui:** keep the live status in the sidebar footer
* **ui:** link the health-checks-off notice to health settings
* **ui:** make preset cards one radio group
* **ui:** make sign-in errors, focus and button contrast accessible
* **ui:** mobile menu scrolls and closes on every navigation
* **ui:** page titles, skip link and screen-reader labels in the shell
* **ui:** put the WebDAV password beside its label
* **ui:** readable warning and success text in light theme
* **ui:** rename Report 1970 file dates to Disable file timestamps
* **ui:** shorten settings hints
* **ui:** show maintenance run reasons
* **ui:** show recent reads ten at a time
* **ui:** show server validation errors on their field
* **ui:** show the provider speed test as a row button
* **ui:** use the Advanced settings toggle in Performance


### Performance Improvements

* **nntp:** add pipe-weight experiment that charges large articles more download slots
* **nntp:** charge large playback articles one download slot per MB
* **ui:** load app pages on demand so sign-in renders first

## 2.0.0-alpha.8 (2026-10-27)


### Features

* **mount:** optional 1970 file dates to match rclone --no-modtime mounts


### Bug Fixes

* **api:** show why an Arr rejected a request
* **mount:** answer GETATTR on an open file from its handle
* **mount:** keep the FUSE session at error when RUST_LOG is set
* **stream:** stream progress only for the two segments read next


### Performance Improvements

* **db:** skip the idle-connection ping before SQLite queries
* **mount:** read kernel requests without a blocking-pool hop when running as root
* **mount:** stop revalidating fixed directories every second
* **nntp:** share decoded bodies with the memory cache instead of copying them
* **queue:** parse PAR2 index articles once as they arrive
* reopen files without re-reading their metadata
* **stream:** skip a body copy on each disk cache write and hit

## 2.0.0-alpha.7 (2026-10-26)


### Features

* **ui:** show warm provider connections in the sidebar


### Bug Fixes

* **mount:** allow group members to unlink completed symlinks
* **mount:** stop FUSE reads stalling forever behind a busy-reader probe
* **nntp:** log what a provider replied when it sends an unexpected response
* **nntp:** retain connection headroom during background requests
* **queue:** group old-style RAR volumes past .r99 with their set
* **queue:** import files whose NZB lists a part twice
* **queue:** stop the article check at the first missing segment of a media file
* **queue:** time out STRM directory checks and writes during handoff
* **ui:** copy keys and stream links on plain-HTTP LAN addresses

## 2.0.0-alpha.6 (2026-10-25)


### Features

* **api:** warn when a read stalls and add stall details to live status
* **mount:** report the effective kernel FUSE limits and queue
* **nntp:** show what each busy provider connection is waiting for
* **stream:** show which stage each waiting read is stuck in
* **ui:** restart from settings to apply startup-only changes


### Bug Fixes

* **deps:** bump the cargo-minor-patch group with 2 updates
* **deps:** bump the npm-minor-patch group in /ui with 6 updates
* **deps:** update ctutils to 0.4.4 for RUSTSEC-2026-0385
* **import:** refuse C# installs older than v1.3.0 before reading their schema
* **stream:** never let a blocked read wait on the read-ahead budget
* **stream:** warn about misaligned segments once a minute per file
* **ui:** make settings usable on touch and guard unsaved changes


### Build System

* **deps:** bump rust-toolchain from 1.99.0 to 1.99.1

## 2.0.0-alpha.5 (2026-10-23)


### Features

* **health:** remove dead library links and have the Arr search again
* **health:** repair migrated files that have no download through the Arr that links them
* **ui:** mark service restarts in the logs
* **ui:** show queue and action-needed counts in the sidebar nav


### Bug Fixes

* **api:** record owners of earlier imports as soon as the Arr is reachable
* **health:** a renamed file no longer counts as replaced
* **health:** never delete a migrated file before its Arrs were asked
* **import:** bring back skipped migrated files the library still links to
* **import:** carry over migrated files whose C# segment list lacks an article
* **import:** find the Arr download of migrated files so broken ones get replaced
* **import:** keep broken migrated files for review instead of deleting them
* **import:** keep broken unowned files for review on installs already migrated from C#
* **import:** list every file the C# import left out
* **import:** recognise library links into the C# mount folder when the mount moved
* **mount:** keep out-of-order kernel reads from resetting the read-ahead
* **nntp:** an article the NZB never listed counts as missing
* **ui:** reword the setting for broken files not imported by an Arr
* **ui:** say nothing to reclaim when compacting a database is skipped
* **ui:** show the maintenance window in the server's time zone

## 2.0.0-alpha.4 (2026-10-23)


### Features

* **api:** remove unlinked files as a scheduled maintenance job
* **db:** compact the databases in the maintenance window
* **import:** carry over the C# unlinked-file cleanup schedule
* **import:** carry the C# download limit over
* **nntp:** cap total download speed from providers
* **ui:** download limit under Settings &gt; Network
* **ui:** explain stalls in the recent reads table
* **ui:** list Maintenance under System in settings
* **ui:** maintenance page with remove unlinked files
* **ui:** move live activity to the middle of the sidebar and shorten the version label


### Bug Fixes

* **api:** give maintenance schemas unique names and query paging params
* **db:** pause background writes while compacting the database
* **health:** catch articles that decode but belong to another part of the file
* **ui:** clearer maintenance job description and schedule toggle
* **ui:** connections in use never exceeds the connection limit


### Performance Improvements

* **db:** keep query planner statistics fresh
* **mount:** cap max playback read-ahead memory at 2000 MB
* **mount:** size preset read-ahead memory for 5, 10 and 20 streams


### Refactors

* **health:** call broken files no Arr imported "unowned"

## 2.0.0-alpha.3 (2026-10-22)


### Features

* **queue:** show import progress and time left


### Bug Fixes

* **health:** judge a segment by the message-id playback reads
* **mount:** serve modified times in whole seconds
* **queue:** blame the NZB, not the providers, when it lacks a file's first segment
* **queue:** fail NZBs that lack segments without downloading the whole file
* **queue:** import obfuscated RAR sets listed out of order
* **queue:** leave out an incomplete non-media RAR member instead of failing the job
* **queue:** wait out the retry backoff when a job's result cannot be written
* **sab:** accept the speedlimit command and ignore it
* **stream:** report a corrupt segment even after the reader streamed past it
* **ui:** keep the explorer video player inside its window


### Performance Improvements

* **queue:** parse, hash and compress NZBs off the async runtime

## 2.0.0-alpha.2 (2026-10-22)


### Bug Fixes

* **import:** read C# times in the container's time zone
* **stream:** hedge a slow last segment


### Performance Improvements

* **nntp:** send hedges only to idle connections
* **stream:** read 60 MB ahead by default

## 2.0.0-alpha.1 (2026-10-21)


### ⚠ BREAKING CHANGES

* **db:** databases created by earlier pre-releases no longer open. Back up the config directory (database, -wal and metrics files), then start with a new database.

### Features

* **api:** add DB-backed settings with an authoritative env overlay, catalog providers and arr instances
* **api:** add per-file read history, most-read files and workload split
* **api:** add provider speed test and pipeline auto-tune
* **api:** add public URL setting under network
* **api:** add read, import, health and cache trends and usage by app to the overview
* **api:** admin API with OpenAPI document and live settings
* **api:** discover which Arr download clients point at this installation
* **api:** download queued and finished NZBs and retry failed jobs from the queue page
* **api:** explorer API with signed player links
* **api:** export redacted traces for bug reports
* **api:** keep logs across restarts
* **api:** list rejected releases and report stuck counts on queued jobs
* **api:** live updates over server-sent events
* **api:** provider download quotas with monthly or block resets, and a timed speed test
* **api:** record usage metrics with live samples, overview history and Prometheus export
* **api:** report container CPU and memory in live metrics
* **api:** reveal stored API and download keys in settings
* **api:** richer overview metrics with per-provider series, records, catalogue and live minute totals
* **api:** run the server with the SAB API and WebDAV on one port, the queue worker and the FUSE mount
* **api:** toggle read tracing and download traces
* **api:** trust local network ranges as reverse proxies by default
* **api:** upload NZBs into a category through the admin API
* **archive:** add a sans-I/O RAR4/RAR5 header scanner that maps members to byte ranges
* **archive:** read 7z headers, including LZMA-encoded ones, and map stored members to byte ranges
* **arr:** clear stuck imports from Arr queues
* **arr:** reconcile owned files against each Arr's library daily
* **arr:** record owners of earlier imports from each Arr's history
* **arr:** register webhooks and delete items their Arr deleted
* **auth:** admin account with argon2id, signed session cookies and an admin API key
* **auth:** let sign-in be required always, off for local addresses, or off
* **core:** add item ids, file metadata and the versioned zstd blob format
* **db:** add SQLite and PostgreSQL storage for items, blobs and config
* **db:** add the metrics store with minute, hour and lifetime rollups
* **db:** broadcast queue, history and health changes
* **db:** health check schedule and results
* **db:** keep unreferenced NZBs for a retention window and prune old history
* **db:** list recent health check results
* **db:** paged, filtered file queries for the explorer
* **db:** query id shards, completed download dirs and remove queued jobs
* **db:** record which item each finished read was of
* **db:** squash migrations into one initial schema
* **db:** store queue and history
* **db:** store the single admin login in accounts
* **health:** analyze media with ffprobe and repair broken MP4 containers
* **health:** choose the check sample size with a slider
* **health:** find the Arr that imported a STRM handoff
* **health:** report playback damage, hide replaced files and retry with 503
* **health:** share a durable per-media search limit
* **health:** show the check schedule and link checked files to the explorer
* **health:** STAT health checks with Sonarr/Radarr repair
* **health:** two-strike checks, damage classification and Arr replacement
* **import:** accept C# admin and WebDAV passwords at the first sign-in
* **import:** carry a C# install's library, history and settings over on first boot
* **import:** carry C#'s STRM setup over and keep its STRM links playing
* **import:** convert the library when the import strategy, STRM key, public URL or mount changes
* **import:** keep Arrs waiting when the upgrade from C# fails
* **import:** map C# settings onto ours in the upgrade report
* **import:** report what importing a C# /config would carry over
* **mount:** log FUSE requests and mount lifecycle
* **mount:** mount the tree read-only over FUSE with remount backoff and kernel tuning
* **mount:** name FUSE readers by process, pid and uid/gid
* **nntp:** add community-maintained provider catalog compiled from providers/*.toml
* **nntp:** add Easyusenet and more provider servers to the catalog
* **nntp:** add implicit TLS, pipelined BODY and zero-copy streaming decode
* **nntp:** add missing provider servers to the catalog
* **nntp:** add pipelined per-provider connection pool with global download permits
* **nntp:** add pipelined STAT and a keepalive warm connection floor
* **nntp:** count breaker trips and provider rescues, trace reply latency and decode
* **nntp:** count provider requests and trace segment fetches
* **nntp:** fail over across providers with per-provider circuit breakers and connection-limit throttling
* **nntp:** fetch and decode yEnc article bodies over one connection
* **nntp:** let diagnostics take a provider exclusively and yield to playback
* **nntp:** log provider outages and connection limits once as warnings
* **nntp:** meter provider downloads and skip providers whose quota is used up
* **nntp:** open connections ahead of demand with prewarm
* **nntp:** route by provider priority levels and skip missed backbones
* **nntp:** skip providers that recently lacked an article
* **par2:** read PAR2 file descriptions and slice checksums from partial files and verify slices
* **queue:** count imports and health check results since start
* **queue:** expand stored archives nested inside archives
* **queue:** fail full disc releases in video categories
* **queue:** fail releases with missing or invalid media and enforce the owning Arr's media type
* **queue:** hand jobs off as STRM files in STRM mode
* **queue:** import and stream AES-encrypted RAR and 7z members
* **queue:** import queued NZBs into /content with PAR2 names, archive members and STAT sampling
* **queue:** import two jobs at once and drop results of jobs removed mid-import
* **queue:** name obfuscated files after their release folder
* **queue:** parse NZBs with SABnzbd's acceptance rules, including gzip and namespaced files
* **queue:** pause the queue or single jobs, configure concurrency and back off retries
* **queue:** requeue imports that stall and fail them on the third stall
* **queue:** return the queued job for a duplicate NZB and record refused NZBs as failed
* **queue:** store Windows-safe file and folder names
* **sab:** add NZBs by URL with mode=addurl
* **sab:** identify as SABnzbd when fetching NZBs
* **sab:** retry failed jobs from their stored NZB
* **sab:** serve the SABnzbd API for adding NZBs, queue and history
* **sab:** tell owning Arrs about finished jobs
* **stream:** add a shared segment cache and performance settings
* **stream:** add seekable segment reader with ordered prefetch
* **stream:** bound decoded bytes in flight with a shared in-order budget
* **stream:** fill missing MPEG-TS segments with null packets
* **stream:** stop playback past too much missing data
* **stream:** trace read-ahead window, connection queueing, hedge wins and drained replies
* **ui:** add a performance settings page
* **ui:** add Network settings with trusted proxies
* **ui:** add NZBs from the queue page with a chosen category
* **ui:** add provider and settings screens
* **ui:** add provider speed test and auto-tune pipeline actions
* **ui:** add sign-in requirement to Settings &gt; Authentication
* **ui:** add sign-in, queue, history and health screens
* **ui:** add Sportarr instances, move providers under settings as NNTP Providers and settings below system
* **ui:** add the overview dashboard, Prometheus toggle and trace export
* **ui:** chip input for download client categories
* **ui:** choose between symlinks and STRM files on the Imports page
* **ui:** collapse subtitle tracks into one media line
* **ui:** confirm the admin password during first-time setup
* **ui:** download a support pack from Settings &gt; Support
* **ui:** edit extra blocked filename patterns in import settings
* **ui:** filter the Explorer by encryption and show it in file details
* **ui:** group repeated reads of a file into one playback row
* **ui:** group settings into platform, automation and system sections and rename account to authentication
* **ui:** health monitoring settings, state filters and needs-attention list
* **ui:** hide system folders in the explorer tree behind a toggle
* **ui:** in-browser player with recovery and playback diagnostics
* **ui:** library explorer with tree, filters, details and removal preview
* **ui:** link completed queue jobs to their files in the explorer
* **ui:** list overview providers in failover order
* **ui:** mute release details after the year in item names
* **ui:** pause and resume the queue and jobs, set import concurrency
* **ui:** preview and follow library conversions from the Imports page
* **ui:** provider quota settings, usage bars, usage reset and timed test progress
* **ui:** redesign the overview dashboard with activity, provider, rescue, record and catalogue panels
* **ui:** replace the logo with a simpler vector mark
* **ui:** restyle with shadcn and the logo palette
* **ui:** rework overview layout, chart controls and stat hierarchy
* **ui:** say on the health page when routine checks are off
* **ui:** serve the embedded web UI
* **ui:** show container CPU and memory on the System page
* **ui:** show each Arr's SABnzbd clients and whether they point here
* **ui:** show history below the queue and drop the history page
* **ui:** show import errors in a details dialog and quiet queue rows
* **ui:** show media analysis and broken containers in the explorer
* **ui:** show mount status and recent logs
* **ui:** show shared backbones and failover order on the providers page
* **ui:** show streaming quality, provider tail latency, workload cost and read history
* **ui:** show the segment cache budget on the memory bar
* **ui:** show trends, usage by app, rejected releases, stall counts and import durations
* **ui:** show version and live activity in the sidebar
* **ui:** show when a newer build is available on main
* **ui:** split segment cache from app memory on the System page
* **ui:** split settings into a page per category
* **ui:** test an Arr connection from Settings &gt; Arr instances
* **ui:** trace reads and show where playback stalled
* **ui:** view the C# import report again from Settings &gt; Support
* **vfs:** list open reads and trace them on demand
* **vfs:** serve /content, /.ids, /completed-symlinks and /nzbs with multipart readers
* **webdav:** serve the tree over WebDAV and /view with ranges, Basic auth and NZB drop-in
* **webdav:** show the client address in read history
* **yenc:** add incremental decode that stops at yEnc control lines and the NNTP terminator
* **yenc:** add rapidyenc-backed yEnc decode, encode and CRC32 crate


### Bug Fixes

* **api:** check for newer releases instead of newer commits on main
* **api:** count only failures the caller sees as errors
* **api:** decimal performance presets that keep at least the previous byte budgets
* **api:** group read usage by the app's first word
* **api:** load library folders saved before they gained an Arr path
* **api:** no trailing dot on links converted from STRM files for extensionless items
* **api:** read the player filter of /reads from the query string
* **api:** say the server keeps no copy of a support pack
* **api:** start with defaults instead of failing on an out-of-range stored setting
* **api:** write the support pack generated_at as an RFC 3339 time
* **arr:** reconcile only after the first discovery found each Arr's clients
* **auth:** say the username or password is wrong when sign-in fails
* **db:** delete a job folder emptied through its subfolders
* **db:** delete job folders left empty when their last file is deleted
* **db:** keep metrics stores that fail migration and quarantine corrupt ones
* **deps:** update rustls to 0.23.46 for RUSTSEC-2026-0346..0349
* **deps:** update rustls-webpki and webpki-roots for distrusted CA advisories
* **health:** keep items when an Arr reports a file missing from disk
* **health:** keep repair owner lookup working after SAB history deletion
* **health:** never replace a file while it is being watched
* **health:** one failing file no longer stops health checks for the library
* **health:** repair migrated files whose download history is gone
* **import:** accept a library folder that holds the mount or STRM directory
* **import:** bring C# health checks scheduled years out within 90 days
* **import:** carry over C# downloads with an empty category or unknown size
* **import:** carry over C# quota usage and storage-group backbones
* **mount:** date fixed directories from server start instead of 1970
* **mount:** give fixed folders a constant date instead of server start
* **mount:** keep FUSE reads in order and survive panics and kills
* **mount:** let Arr apps import links from the FUSE mount
* **mount:** measure first byte from the first read, not from open
* **mount:** warn when FUSE readahead can't be raised in Docker
* **mount:** warn when the mount is not visible outside the container
* **nntp:** a STAT success no longer resets the breaker back-off
* **nntp:** count a dropped provider connection as one failure
* **nntp:** fail over to the next provider when a stream read times out
* **nntp:** fail over when a provider serves the wrong part of a post
* **nntp:** probe a tripped provider once its cooldown ends
* **nntp:** report unavailable rather than corrupt when a provider was skipped
* **nntp:** requests that finish after a trip no longer close the breaker
* **nntp:** stop hung new connections from stalling playback
* **nntp:** stream reads give up after 30 s without a download slot
* **queue:** cap each import at 16 provider requests across all steps
* **queue:** fail over when a provider serves the wrong article during import
* **queue:** one crashing import no longer stops the queue
* **queue:** rename every file of packs that carry one PAR2 set per file
* **sab:** create category folders up front so Arr path checks pass
* **sab:** match parameter and NZB file field names case-insensitively
* **stream:** keep disk cache recency across restarts
* **stream:** stamp body progress at arrival and allow per-reader experiment switches
* **ui:** align overview tile trends and show short read times in seconds
* **ui:** allow picking NZB files on iOS
* **ui:** clarify the read-ahead hint
* **ui:** drop decimals from overview activity totals
* **ui:** fit provider settings on mobile and name slider thumbs
* **ui:** fit the player to the window and warn about undecodable audio
* **ui:** focus the username field on the sign-in page
* **ui:** format sub-millisecond first bytes and single stalls in read history
* **ui:** give settings section headers their own tier
* **ui:** indent the orphan action under auto-repair
* **ui:** mute release details in overview file names
* **ui:** open the player on plain-HTTP LAN addresses
* **ui:** pluralize held reconciliation counts
* **ui:** put Add Arr instance at the top like Add provider
* **ui:** queue page no longer crashes when the default category is empty
* **ui:** rename the providers settings link to Providers
* **ui:** scroll a new Arr instance fully into view
* **ui:** scroll dialogs that are taller than the window
* **ui:** scroll to the file details card when it opens in Explorer
* **ui:** show an error with a reload button instead of a blank page
* **ui:** show sizes, speeds and tuning in decimal MB and GB
* **ui:** show the hostname, port, TLS and backbone a provider profile sets
* **ui:** show the orphan action only while auto-repair is on
* **ui:** stop asking to convert a library that needs no changes
* **ui:** stop library conversion buttons from saving settings
* **ui:** wrap page header actions on narrow screens


### Performance Improvements

* **db:** index job folders, NZB references and latest health checks
* **db:** keep an hourly provider-bytes summary for metrics records
* **db:** look up latest health only for the explorer page
* **db:** open the metrics store in the metrics task
* **mount:** raise FUSE background limits inside containers
* **nntp:** keep two connections warm to each primary provider
* **nntp:** serve waiting playback requests before imports and health
* **nntp:** spread requests across idle connections before pipelining
* **nntp:** stream decoded body chunks and skip requests cancelled while queued
* **nntp:** wait for a connecting slot instead of queueing behind a busy connection
* **sab:** filter and page history in SQL
* **stream:** cache bodies that arrive after their reader left
* **stream:** hedge slow head segments and warn on size mismatches
* **stream:** keep the previous segment so out-of-order reads do not reset prefetch
* **stream:** keep the read-ahead open when playback keeps pace with downloads
* **stream:** open the read-ahead window fully after the first segment
* **stream:** prewarm connections when a read window starts
* **stream:** serve the awaited segment as it arrives and open bounded ranges fully
* **stream:** stream every prefetched segment in as it arrives


### Refactors

* **health:** move the Arr client into an arr crate shared by all six profiles


### Build System

* **docker:** build the web UI into the image
* **docker:** include ffprobe in the runtime image
* **docker:** move the image and release builds to Ubuntu 26.04
* **docker:** ship the server as an ubuntu:24.04 image with FUSE support
* target glibc on Ubuntu 24.04 instead of musl
