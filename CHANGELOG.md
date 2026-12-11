# Changelog

## [0.1.1](https://github.com/stopinet/orrery/compare/v0.1.0...v0.1.1) (2026-12-11)


### Features

* **app:** adopt gpui-kit 0.13 DataTable enhancements ([#20](https://github.com/stopinet/orrery/issues/20)) ([7165dca](https://github.com/stopinet/orrery/commit/7165dcab61e5d3b8fbe0601406e21287e0354464))
* **app:** harden stacked dialogs with DialogId and add LiveRegion announcements ([#22](https://github.com/stopinet/orrery/issues/22)) ([daf8bfb](https://github.com/stopinet/orrery/commit/daf8bfb0cfcaf84bed2291e5a7a16eb649f2868b))
* **app:** improve yaml editing and diff review with gpui-kit 0.13 APIs ([#21](https://github.com/stopinet/orrery/issues/21)) ([19cff36](https://github.com/stopinet/orrery/commit/19cff36b492ae0f3ecf1312fa604ddc10857d4cf)), closes [#15](https://github.com/stopinet/orrery/issues/15)
* improve pod diagnostics, kubeconfig hot-reload, export, themes, and settings ([#10](https://github.com/stopinet/orrery/issues/10)) ([06f62d3](https://github.com/stopinet/orrery/commit/06f62d3961689c8b9d90525319f5915c4aa87790))


### Bug Fixes

* **ci:** skip duplicate release PR on draft release and omit wixpdb ([#3](https://github.com/stopinet/orrery/issues/3)) ([95bc7a7](https://github.com/stopinet/orrery/commit/95bc7a7f8685cdfdde9008f6e5492e2073680260))
* harden secret redaction, Debug hygiene, log timestamps, and jsonpath ([#9](https://github.com/stopinet/orrery/issues/9)) ([85a3ae1](https://github.com/stopinet/orrery/commit/85a3ae1b1fe0264156e63cb0e02456e2203c9544))
* harden watch lifecycle, mutation guards, and safety checks ([#6](https://github.com/stopinet/orrery/issues/6)) ([77eb2cd](https://github.com/stopinet/orrery/commit/77eb2cd0761b2b1d3edd741bc990f0a224e2b1b9))


### Performance Improvements

* **app:** switch gpui-kit backend to gpui-fast for beyond-window popovers ([#23](https://github.com/stopinet/orrery/issues/23)) ([7e00ebb](https://github.com/stopinet/orrery/commit/7e00ebb274309c8b2b507b42d49680a14dcbc71b))
* eliminate rendering and backend performance hotspots ([#11](https://github.com/stopinet/orrery/issues/11)) ([cc68607](https://github.com/stopinet/orrery/commit/cc68607554eb05cfe7883cf613be65d175b66bf2))

## 0.1.0 (2026-12-10)


### Features

* **actions:** pause and resume rollouts, run CronJobs now, cordon nodes ([b481349](https://github.com/stopinet/orrery/commit/b4813499c8a93e7f20296e08c28682c678697a8e))
* **actions:** permission check, Flux overview buttons and palette actions ([a703c88](https://github.com/stopinet/orrery/commit/a703c88960957c952ee0385e8d35d00670413f03))
* **actions:** reconcile, suspend and resume Flux, restart workloads, delete pods ([c110e35](https://github.com/stopinet/orrery/commit/c110e354f56dc6830a3adafea02f6cbfc26c72c5))
* **actions:** scale, roll back to a revision, suspend and resume CronJobs ([be6f149](https://github.com/stopinet/orrery/commit/be6f149271177d38725f90805cb097eae42adf42))
* add Storage, Access Control, Helm, Custom Resources and Administration pages ([fa398a0](https://github.com/stopinet/orrery/commit/fa398a09131a737a45c849fccea66604e6ee196d))
* **app:** draw the title bar in the app's theme ([89c07cf](https://github.com/stopinet/orrery/commit/89c07cf6e19d7ab02588c2e3305cf3f00d7eab13))
* **apply:** apply YAML files with a dry-run check and a diff per object ([9da42e0](https://github.com/stopinet/orrery/commit/9da42e097bbe2e27eb4515319814d72bf1841794))
* **app:** open beside with Ctrl/⌘+click, a cluster scope per pane, restore the layout ([13f735d](https://github.com/stopinet/orrery/commit/13f735d1cc7852d712083b542b53ea2890cde046))
* **app:** split view with two panes, each with its own history ([68a93a2](https://github.com/stopinet/orrery/commit/68a93a2f5f178f38e714a1382e28db14fdce60e6))
* cluster sessions, hub and store-backed live tables (milestones 2-3) ([a9b9132](https://github.com/stopinet/orrery/commit/a9b91328b5d2649c5e81d6df6a6badd013dbf7d0))
* **compare:** compare objects across clusters and show rollout history ([f78c509](https://github.com/stopinet/orrery/commit/f78c5090c781274d34a8078dd3264be112a8c01c))
* edit an object's YAML with a dry run, a reviewed diff and the production guard ([d885e4e](https://github.com/stopinet/orrery/commit/d885e4e74d7bb6d15187e25018b07ae699f5ed0d))
* filters and tabs, object detail, YAML and log streaming (milestones 4-6) ([01f9f0b](https://github.com/stopinet/orrery/commit/01f9f0b2375c5f9f46e1a5eb073174bd1de9cfbd))
* **flux:** add a cross-cluster Flux overview ([d331b9e](https://github.com/stopinet/orrery/commit/d331b9e47536446dc3cdee3256519b927de5fadc))
* **flux:** Flux detail views and "Managed by" links ([604f90e](https://github.com/stopinet/orrery/commit/604f90eed4b3df210b13c41ea6249d33fa1dee5f))
* **flux:** show a Kustomization's applied objects and test the review fixes ([91fb41d](https://github.com/stopinet/orrery/commit/91fb41df6348cfffff3f242da5be4b316fdb1ce7))
* **forwards:** Services, a chosen local port, and restore at start ([44b3043](https://github.com/stopinet/orrery/commit/44b30430d01d7a453c695ab42436a270b7b7fc05))
* **graph:** add an Argo CD style resource graph for Flux objects ([4764098](https://github.com/stopinet/orrery/commit/4764098339a7bbb61c6e62daecbbebec5d6ae9fa))
* **graph:** graph Services to their pods, open nested Flux objects and explain failures ([e814ace](https://github.com/stopinet/orrery/commit/e814ace7356955e1ca029d26dfc06357537559a5))
* **graph:** graph workloads, Services and Ingresses ([ed5f130](https://github.com/stopinet/orrery/commit/ed5f1306d7c07852b74861495ffdc8bff302f866))
* **graph:** highlight all copies of an object drawn more than once ([32bbcac](https://github.com/stopinet/orrery/commit/32bbcac7cb0a6d4f34bf057cc385e1e80ee93063))
* **graph:** node graphs and cluster usage history ([2b8406f](https://github.com/stopinet/orrery/commit/2b8406f1f418466b9193a672b22f0191b73a5dba))
* **graph:** pod graphs ([4fad6e7](https://github.com/stopinet/orrery/commit/4fad6e7b2c8b93c8c0346dd148588869c1bbaaa7))
* **health:** metrics bars and Health page (milestone 7) ([d1c0dc6](https://github.com/stopinet/orrery/commit/d1c0dc648e4a04b81a681ea91f2f7520ff355806))
* **helm:** show Helm chart and app versions ([bffa9ac](https://github.com/stopinet/orrery/commit/bffa9ac8c99590b70310ae076c738546c20a8209))
* integration tests, performance pass, CI and README (milestone 9) ([c1031b0](https://github.com/stopinet/orrery/commit/c1031b06eb2a99e398245f27e6f12e7860ebd021))
* **kube:** discover custom resources after a cluster goes live ([338376e](https://github.com/stopinet/orrery/commit/338376eac6e7bfae30a01634d84a11b41edfdbda))
* **logging:** write logs to a size-capped file in the platform's log folder ([6de66b4](https://github.com/stopinet/orrery/commit/6de66b41732a3c36e0a4e9c6832c06ecb209f315))
* **logs:** logs for workloads and Services ([e5883ee](https://github.com/stopinet/orrery/commit/e5883ee288d0b0ed7faa152945a80ca7eabca198))
* **logs:** search with several words, exclusions, phrases and highlights ([f2bded8](https://github.com/stopinet/orrery/commit/f2bded8bd93ebb894f14447c152dc2c3d1986ded))
* **metrics:** usage history ([6d107e2](https://github.com/stopinet/orrery/commit/6d107e28fa5b327375e7dc2d4cea0028f141babe))
* **nav:** remember a detail page's tab and graph view when going back ([3ad01e3](https://github.com/stopinet/orrery/commit/3ad01e38f8f95fe42c672030b55c5d7789992d5e))
* **packaging:** ship the licences of the Rust crates compiled in ([29f755d](https://github.com/stopinet/orrery/commit/29f755debdd7c757e9745ba0a6aa29c783b4af42))
* **palette:** command palette (milestone 8) ([793af15](https://github.com/stopinet/orrery/commit/793af157e054998f1935abcdee5dd72ec0d41821))
* **palette:** search Helm releases and every kind already loaded ([0e91d48](https://github.com/stopinet/orrery/commit/0e91d48ee081a4f99cc092d765d159903775e9f2))
* **pods:** debug containers for pods without a shell ([be8ece1](https://github.com/stopinet/orrery/commit/be8ece106591faf0da7d9f5aefd26e1bf5506776))
* **pods:** shell into containers and forward ports ([2a6ef1c](https://github.com/stopinet/orrery/commit/2a6ef1c3409e2464800b3445cc57171a4e98e03d))
* **shell:** find in the scrollback and mouse reports for programs ([ddcf7d8](https://github.com/stopinet/orrery/commit/ddcf7d8391dbf3cf916e8dda9d1e176affcce65e))
* **shell:** type through the platform's text input for dead keys and IMEs ([610845d](https://github.com/stopinet/orrery/commit/610845d645c0fc7c88643af27712be4bf78892ab))
* **tables:** fit tables to the window and hide GitOps kinds no cluster serves ([0f24699](https://github.com/stopinet/orrery/commit/0f246991357bf9dbbb112f03df4c6590373fbc43))
* **ui:** kind icons in graph nodes and detail headers ([a5c87a3](https://github.com/stopinet/orrery/commit/a5c87a3e9977c978f976d94141531104a70b4c07))
* **windows:** show the Orrery icon in the taskbar ([ab360dc](https://github.com/stopinet/orrery/commit/ab360dcc39e7a828978da416516a83efcf3b3afe))
* workspace, app shell, theme and sidebar (milestone 1) ([971b897](https://github.com/stopinet/orrery/commit/971b897a8ffefbc8a466705b94b7d208430202e5))


### Bug Fixes

* **actions:** review findings on permission answers and the palette ([2d185f4](https://github.com/stopinet/orrery/commit/2d185f4ab2125895ddb70ad93c704efc89b20e42))
* **actions:** review findings on run now, pause and cordon ([2aae4d8](https://github.com/stopinet/orrery/commit/2aae4d8334e9b0ce09d8b941d7344539b91e0b13))
* **actions:** review findings on scale, roll back and CronJob resume ([345f248](https://github.com/stopinet/orrery/commit/345f2480c0f3d37c6b918b1cb8ecce6c6eb820d1))
* **actions:** review findings on stale checks, production names and wording ([95ee054](https://github.com/stopinet/orrery/commit/95ee054d982eb502111bccf34b265ac1e76f7f95))
* **actions:** review findings on the actions ([8a97e9f](https://github.com/stopinet/orrery/commit/8a97e9f358c2eba49c7a3696e2163732ee7cedaa))
* **apply:** stop at the first refusal, classify stale objects, dedup after namespaces ([0ad6438](https://github.com/stopinet/orrery/commit/0ad64387311df5f99b600842a82485724f48832d))
* **app:** review fixes for split view ([b6f5d1e](https://github.com/stopinet/orrery/commit/b6f5d1e6a10205f55360aef7f5d22cea8aa0574e))
* **app:** second review pass on split view ([d9d44cd](https://github.com/stopinet/orrery/commit/d9d44cd538e66d87d9ee7819fbc148a04409479f))
* **app:** split view review findings ([e4dc8e1](https://github.com/stopinet/orrery/commit/e4dc8e1683e9fa97ca8b2e46de683478fa569d3a))
* **ci:** debug-container test image and the notices output directory ([733b0e3](https://github.com/stopinet/orrery/commit/733b0e382dacdb77e67c60cddfedfef21ea87c92))
* **ci:** set release-please initial version to 0.1.0 and fix Cargo.lock paths ([c1ec0f4](https://github.com/stopinet/orrery/commit/c1ec0f46313f7d9d38f2df0010807a2cec518bd0))
* **compare:** review findings on Compare and Revisions ([1d3651a](https://github.com/stopinet/orrery/commit/1d3651ae1c6929ce90221f3f72d2d290afea954c))
* **flux:** review findings on the Flux overview ([3d3717f](https://github.com/stopinet/orrery/commit/3d3717f74052c3b181caed176cb6fda6103689f9))
* **forward:** keep the refusal of a port that answers nothing ([e7ae60a](https://github.com/stopinet/orrery/commit/e7ae60a705c808b78831afa00babc43d6321bcd3))
* **graph:** reveal expanded groups and keep the problem count steady while loading ([946bdbe](https://github.com/stopinet/orrery/commit/946bdbe7dbcbf00d60f4af58861860ec68da0089))
* **graph:** review findings in the Flux graph and causes card ([c4b1b30](https://github.com/stopinet/orrery/commit/c4b1b304b13ccd82506fac1db7a87cf204c9add7))
* **graph:** review findings on failed kinds, reveal target and memory limit ([39e78c9](https://github.com/stopinet/orrery/commit/39e78c9c316c5bc49eedd70e2b49169cc7e4f770))
* **graph:** review findings on group reveal and the loading state ([95085dd](https://github.com/stopinet/orrery/commit/95085dd756e45b92c488fe74aa8c5450a9280406))
* **graph:** review findings on node graphs and cluster history ([7dd2a3c](https://github.com/stopinet/orrery/commit/7dd2a3c2d62d9d67faacd9e111f1df15848d6ab9))
* **graph:** review findings on pod graphs ([a7cef93](https://github.com/stopinet/orrery/commit/a7cef9341d9dc8f260efac71d4695e47aa83881a))
* **graph:** review findings on the copy highlight ([a6299a5](https://github.com/stopinet/orrery/commit/a6299a5f7b948aca7a615a0a280561ba32e7d720))
* **graph:** review findings on the workload graphs ([870d114](https://github.com/stopinet/orrery/commit/870d1146f8f1f6c13e66b1d3cef84154a9562b23))
* **graph:** stop endless loading in Applied objects and reveal opened nested nodes ([d4a1d1d](https://github.com/stopinet/orrery/commit/d4a1d1d4550f329be6bbdb72f8874fb24ab8b0ab))
* issues found in code review ([ed03996](https://github.com/stopinet/orrery/commit/ed03996b9b30d28df0db9485c43148156f15971b))
* **logging:** review findings on the log file ([5cb9011](https://github.com/stopinet/orrery/commit/5cb901174ec2b1213b9bb353bae26aaf13cdaa10))
* **logs:** review findings on log search ([22c9451](https://github.com/stopinet/orrery/commit/22c94516a86aee1c789d5c5fe9a7d3bf6d5de276))
* **logs:** review findings on workload logs ([2523805](https://github.com/stopinet/orrery/commit/252380560e56f4e07827003b0e7d9eb36aca5bda))
* **metrics:** review findings on usage history ([3fc659c](https://github.com/stopinet/orrery/commit/3fc659c604c0fec154cc5c3a1dd051a2ced9cc4b))
* **packaging:** ship licence notices; line up graph node names ([c2875cc](https://github.com/stopinet/orrery/commit/c2875ccd6ceb34ccfe106d6c6045b0a39cb5950a))
* **palette:** list commands first when they match better than resources ([d10e12f](https://github.com/stopinet/orrery/commit/d10e12f690bfd3af95ac6e7c4d5b9c566a1a5665))
* **palette:** review findings on the command/resource order ([20a029a](https://github.com/stopinet/orrery/commit/20a029a80bb7edb36f80d311a7d743efe28789a4))
* **pods:** review fixes for shells and port-forwards ([ee404ef](https://github.com/stopinet/orrery/commit/ee404ef6e8502d37a68f223fb67be5e2f4c2ae2f))
* **release:** review findings on the release workflow ([ce792fe](https://github.com/stopinet/orrery/commit/ce792feb2f5c73e4cbf624238bc6b60ba568acbd))
* review findings on the large-cluster pass ([7708cd8](https://github.com/stopinet/orrery/commit/7708cd8bbaa637fe4c4ec85196cdc6fe53766c6a))
* **scripts:** avoid SIGPIPE failures under pipefail in dev-cluster.sh ([b432cc3](https://github.com/stopinet/orrery/commit/b432cc3445838ba4234b3ae05f4358595082f63d))
* **shell,forwards:** review fixes for find tracking, debug reattach and restore ([1c84d8f](https://github.com/stopinet/orrery/commit/1c84d8f5f1be37cacb793e6d11af3d6bd915f3ad))
* **shell,forwards:** review fixes for find, mouse, debug and forwards ([428a71b](https://github.com/stopinet/orrery/commit/428a71b8f230bb9d5b4dc7cf584bdedcb32fd709))
* **shell:** commit composed text on unmark and keep composing in view ([385aed4](https://github.com/stopinet/orrery/commit/385aed4a81d63261d55147bcf1bc83c5d5a5fc7a))
* **shell:** Option and AltGr type their characters ([80e73fb](https://github.com/stopinet/orrery/commit/80e73fb1f84ad9336959598ac45e619293165a7a))
* **ui,packaging:** icon and notices review fixes ([71bd28c](https://github.com/stopinet/orrery/commit/71bd28c207ce0f9ea82e2efec4d6600f298ddef3))
* **ui:** graph toolbar clicks no longer open the node beneath ([672d510](https://github.com/stopinet/orrery/commit/672d510acb9f78a1d5fc3d67d421614039345b6a))
* **ui:** graph toolbar lets scrolling through and pans follow over it ([582ea8c](https://github.com/stopinet/orrery/commit/582ea8cf61b083e727e4c98561ac313f6929d43d))
* **ui:** kind icon review fixes ([7248392](https://github.com/stopinet/orrery/commit/7248392c8768fcf11fff4d0790d0599ba201c9c3))
* **ui:** rasterise kind icons at the size they are drawn ([7e52086](https://github.com/stopinet/orrery/commit/7e52086f10282a9041c0079d290cbc9e1ac77af0))
* YAML edit review findings ([2d2c43b](https://github.com/stopinet/orrery/commit/2d2c43b0448f4146ec7a20ae42c20c81d61730c1))


### Performance Improvements

* **graph:** cache the Flux graph between repaints ([9b47772](https://github.com/stopinet/orrery/commit/9b477721797a3ca1a9934944cc3c19f15d766027))
* **kube:** show initial loads as they arrive and use streaming lists where supported ([e3ec76c](https://github.com/stopinet/orrery/commit/e3ec76c96cc5afefd6cb2f85ce2a4191e48354ab))
* large-cluster pass with background graph builds and prompt re-watching ([7523fc5](https://github.com/stopinet/orrery/commit/7523fc56ce3275683eea5ea56764b418278fa80b))
