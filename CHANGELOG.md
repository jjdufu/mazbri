# Changelog

## [0.8.5](https://github.com/jjdufu/mazbri/compare/v0.8.4...v0.8.5) (2026-12-19)


### Bug Fixes

* **ops:** 收敛流量页时间窗与跨保留期切 Tab，并对齐概览页 security_top 多日窗口 ([#140](https://github.com/jjdufu/mazbri/issues/140)) ([af4c7f7](https://github.com/jjdufu/mazbri/commit/af4c7f7000ac043572b08ffdf0afdf57edc1c417))

## [0.8.4](https://github.com/jjdufu/mazbri/compare/v0.8.3...v0.8.4) (2026-12-18)


### Bug Fixes

* **observability:** 归档与 SHA-256 门控、OTLP 冗余属性剥离及根 Span 1ms 微秒计时阈值 ([#138](https://github.com/jjdufu/mazbri/issues/138)) ([dd0987f](https://github.com/jjdufu/mazbri/commit/dd0987faf1bc0e598f0bdbff33a45296eeaaebca))

## [0.8.3](https://github.com/jjdufu/mazbri/compare/v0.8.2...v0.8.3) (2026-12-18)


### Bug Fixes

* **audit:** 全量落地代码审计 51 项整改（安全门禁、数据面并发、可靠性与结构收敛） ([#136](https://github.com/jjdufu/mazbri/issues/136)) ([de4206c](https://github.com/jjdufu/mazbri/commit/de4206cdd69ae23a72473d569607e3f586d09500))

## [0.8.2](https://github.com/jjdufu/mazbri/compare/v0.8.1...v0.8.2) (2026-12-17)


### Features

* **vault,cbpro,gateway,mgmt,billing,web:** 落地 Payload Vault 报文库、CBPro 降本直出与静默运维全栈能力 ([3437ed0](https://github.com/jjdufu/mazbri/commit/3437ed0e1be6862360669d714fe3d69eacba4826))
* **vault,cbpro,gateway,mgmt,billing,web:** 落地 Payload Vault 报文库、CBPro 降本直出与静默运维全栈能力 ([7501ac4](https://github.com/jjdufu/mazbri/commit/7501ac44c09e864face468a2010b1d81b8a70be9))

## [0.8.1](https://github.com/jjdufu/mazbri/compare/v0.8.0...v0.8.1) (2026-12-17)


### Performance Improvements

* **billing,analytics:** 重构 L3 计费对账单趟位掩码查询并修复分析侧主键前缀与预聚合路由 ([29d9fa7](https://github.com/jjdufu/mazbri/commit/29d9fa7e1749fcc98c9bb82c6536b12453274d5b))

## [0.8.0](https://github.com/jjdufu/mazbri/compare/v0.7.30...v0.8.0) (2026-12-17)


### ⚠ BREAKING CHANGES

* **security,compat:** 升级上游凭据逐行 AAD 绑定并清理全栈无用兼容层 ([#131](https://github.com/jjdufu/mazbri/issues/131))

### Features

* **security,compat:** 升级上游凭据逐行 AAD 绑定并清理全栈无用兼容层 ([#131](https://github.com/jjdufu/mazbri/issues/131)) ([18387b3](https://github.com/jjdufu/mazbri/commit/18387b3584ced47c07b714440f4bf9a1c8af7409))

## [0.7.30](https://github.com/jjdufu/mazbri/compare/v0.7.29...v0.7.30) (2026-12-17)


### Features

* **billing:** 落地 PG 3d 幂等窄表与 ClickHouse 实扣凭证对账架构 ([1d98113](https://github.com/jjdufu/mazbri/commit/1d981136beb2baf4a37a5def0b0f101b75cae88d))


### Bug Fixes

* **mgmt:** 修复静态资源缓存分级、HEAD 短路绕过与缺失资产回退 ([b5383fe](https://github.com/jjdufu/mazbri/commit/b5383fef91dff3c7d06b833c3033ca78ad608dbf))

## [0.7.29](https://github.com/jjdufu/mazbri/compare/v0.7.28...v0.7.29) (2026-12-16)


### Features

* **storage:** 落地 ClickHouse C1-C5 与 PostgreSQL P1-P5 存储瘦身与保留期守卫 ([40ead11](https://github.com/jjdufu/mazbri/commit/40ead11f94ee095b35a36e0c4b181063c1a55ceb))
* **web:** 精简调用列表请求IP、统一长标识中间省略并修复全站复制按钮位置偏移 ([cb498bb](https://github.com/jjdufu/mazbri/commit/cb498bba1a2b5346d6c479a786a250b6b471de6a))


### Bug Fixes

* **web:** 强制表格列宽不低于表头最小宽度，根治全站短表头省略截断 ([f43b3a7](https://github.com/jjdufu/mazbri/commit/f43b3a78aa6afeeb9445ce7a6e2a53437d923d80))
* **web:** 恢复上游耗时与平台耗时独立可排序列并消除返回码列后空白 ([30a348a](https://github.com/jjdufu/mazbri/commit/30a348a77800fc7752bb43030a3c6566f75ee450))

## [0.7.28](https://github.com/jjdufu/mazbri/compare/v0.7.27...v0.7.28) (2026-12-15)


### Performance Improvements

* **gateway,bypass,core,mgmt:** 优化传输加密热路径、Redis P2C 与 Script EVALSHA、PG 指标计时及上游令牌软刷新 ([b687621](https://github.com/jjdufu/mazbri/commit/b68762152f41fef29b4c6a1f76dfceeb80249e87))
* **gateway,bypass,core,runtime,routing:** 优化零爬坡冷启动大并发长尾（全槽位预热、槽位配置哈希追踪、制品预热与 WS/Redis 保活） ([43efa2b](https://github.com/jjdufu/mazbri/commit/43efa2bc9f7f6049f8d6b579af0de9edad8f9f6d))

## [0.7.27](https://github.com/jjdufu/mazbri/compare/v0.7.26...v0.7.27) (2026-12-15)


### Bug Fixes

* **deps:** 升级 ecdsa 至 0.17.1 修复 RUSTSEC-2026-0675 漏洞 ([4171e18](https://github.com/jjdufu/mazbri/commit/4171e186d424233234fbf86d6145c363e6eb511c))


### Performance Improvements

* **auth,gateway,bypass:** 优化 /auth/token 换票热路径与制品缓存，补齐 HMAC 凭证预热及条件连接驱逐 ([1ca2fe6](https://github.com/jjdufu/mazbri/commit/1ca2fe67a9e53ad09adece2ea1b4f85093ae13fe))

## [0.7.26](https://github.com/jjdufu/mazbri/compare/v0.7.25...v0.7.26) (2026-12-14)


### Bug Fixes

* **gateway,admin:** 修复明文租户加密配置缓存15分钟硬过期、补齐密钥单飞并异步化指标编码 ([a4cfd11](https://github.com/jjdufu/mazbri/commit/a4cfd11f3b9d9c3b84264175353d4e87826dbc54))

## [0.7.25](https://github.com/jjdufu/mazbri/compare/v0.7.24...v0.7.25) (2026-12-14)


### Performance Improvements

* **gateway,bypass,upstream-runtime:** 统一出向连接池参数、并发握手限流与周期保活预热 ([43c7142](https://github.com/jjdufu/mazbri/commit/43c71420223f150efa86a2f6ee5937c8b2364226))

## [0.7.24](https://github.com/jjdufu/mazbri/compare/v0.7.23...v0.7.24) (2026-12-13)


### Bug Fixes

* **core,gateway,tls:** 显式提升全服务 TCP listen backlog 根治冷启动 SYN 队列溢出 ([5106cf3](https://github.com/jjdufu/mazbri/commit/5106cf30b5b8d1713902b358991ad2a5e691e0c6))

## [0.7.23](https://github.com/jjdufu/mazbri/compare/v0.7.22...v0.7.23) (2026-12-13)


### Bug Fixes

* **core:** 收敛 Redis 池 TCP_USER_TIMEOUT 上限并限制并发替槽防冷突发重连风暴 ([2dbb989](https://github.com/jjdufu/mazbri/commit/2dbb989fedbee7288e94ed5db37dfc6863f1a1c3))

## [0.7.22](https://github.com/jjdufu/mazbri/compare/v0.7.21...v0.7.22) (2026-12-13)


### Features

* **ops,web:** 优化筛选栏宽度与列对齐、重构基础设施页并引入 15s 静默刷新 ([5eb174c](https://github.com/jjdufu/mazbri/commit/5eb174c06c0aa6fe869738153bf7b6d31290fb42))
* **ops:** 重构前后端时间区间分区体系并解耦日期选择器快捷项 ([8f910a4](https://github.com/jjdufu/mazbri/commit/8f910a4a40bb09a1dea83420fdf97a97378f3ff4))
* **ui:** 消除全站列表横向滚动条并收敛超宽表格列结构 ([b402377](https://github.com/jjdufu/mazbri/commit/b402377c651e64f8c5d17cbaf26e13ee07c5cdd5))
* **web:** 工作台鉴权路径助手内嵌输入框并将“移动到”收拢为二级浮层子菜单 ([d7a15c7](https://github.com/jjdufu/mazbri/commit/d7a15c7f0248bd7ad3fdfb6ec3585b7b9643b1aa))
* **web:** 统一工作台表单排版基元、重构侧栏与顶栏响应式并修复鉴权状态缺陷 ([b07c5e0](https://github.com/jjdufu/mazbri/commit/b07c5e065b97467ff9b7ff7015b29984791fc1a4))
* **web:** 统一毛玻璃材质体系，亮色通透、暗色 Arc 风格有色磨砂 ([9fdde12](https://github.com/jjdufu/mazbri/commit/9fdde12e57061a152a19878a15f66aceac6384cd))


### Bug Fixes

* **ops,web:** 修复静默自动刷新中止前台请求导致 loading 卡死的竞态 ([e3d33a5](https://github.com/jjdufu/mazbri/commit/e3d33a5fa30e175ceabd5316f6131783c243ddec))
* **ops,web:** 恢复图表划选缩放模式并将全站自动刷新默认置为关闭 ([ac3d134](https://github.com/jjdufu/mazbri/commit/ac3d13433811866b81f022a8129867a2cd505374))
* **ui:** 修复 Tailwind v4 缺少 class-based dark 变体导致系统暗色反色泄漏，并压缩工作台接口 Tab 高度至 30px ([eaba73f](https://github.com/jjdufu/mazbri/commit/eaba73f808d89d87fb4e449f1fb31465848555f0))
* **ui:** 修复亮色白瓷按钮 Hover 背景反馈与 Tailwind 级联覆盖问题 ([d35243f](https://github.com/jjdufu/mazbri/commit/d35243fcad62faccce86dbed3526cb15278aad70))
* **web:** 平衡工作台编辑区留白与表单分档宽度，消除贴边与宽屏过分拉伸 ([7347b3a](https://github.com/jjdufu/mazbri/commit/7347b3a3427feffb0ba5569ba003914eff935a7e))
* **web:** 恢复工作台编辑区全宽对称满铺并去除多余左侧缩进与右限宽 ([22be48c](https://github.com/jjdufu/mazbri/commit/22be48cb9ca231771edc39897a53f8433a1ec3bd))
* **web:** 统一全站下拉/上拉菜单与补全浮层的宽度贴合及防错位定位 ([1515186](https://github.com/jjdufu/mazbri/commit/1515186df3db4024856dc7b3eed9980bf0637f6d))
* **workbench:** 彻底移除左右分屏并固定上下分屏，批量编辑升级带行号编辑器且保留空白多行 ([204101c](https://github.com/jjdufu/mazbri/commit/204101c9fb00c77d43bd49f2e2abc813437dc53e))
* **workbench:** 拖拽手柄改为单行隐藏、多行常显半透明 ([a7e90e2](https://github.com/jjdufu/mazbri/commit/a7e90e2372764da1731e782f4c9c5290177b87d5))
* **workbench:** 接口标签栏升级浏览器式渐进压缩、固定新建按钮并彻底移除横向滚动条 ([1947807](https://github.com/jjdufu/mazbri/commit/194780748f2c69a11baf8c6a3ea9a9ea51eb951e))

## [0.7.21](https://github.com/jjdufu/mazbri/compare/v0.7.20...v0.7.21) (2026-12-11)


### Performance Improvements

* **billing,auth:** 重构计费对账两阶段流式比对并补充 API Key 验密单飞合并与背压保护 ([cf828f9](https://github.com/jjdufu/mazbri/commit/cf828f95be59fe11d69dd0c162d4b5bcfc96bd5c))

## [0.7.20](https://github.com/jjdufu/mazbri/compare/v0.7.19...v0.7.20) (2026-12-11)


### Features

* **core,runtime,bypass,gateway,mgmt,web:** 支持免代码连接器 multipart/form-data 编排并统一工作台视觉交互 ([f1878c9](https://github.com/jjdufu/mazbri/commit/f1878c9881491ad194c69941f0125db88db8831f))

## [0.7.19](https://github.com/jjdufu/mazbri/compare/v0.7.18...v0.7.19) (2026-12-10)


### Features

* **gateway,mgmt,web:** 换票单IP限流默认置零关闭并支持控制面热配置 ([c62a1cc](https://github.com/jjdufu/mazbri/commit/c62a1ccad000a686689f22c5af9f99f084e382ca))


### Bug Fixes

* **billing:** 延迟并按 (bucket_1m, shard) 升序批量写分钟汇总以根治多租户扣费死锁 ([0f891ef](https://github.com/jjdufu/mazbri/commit/0f891ef6bfa886388fb0257aec4faf6830354f15))

## [0.7.18](https://github.com/jjdufu/mazbri/compare/v0.7.17...v0.7.18) (2026-12-10)


### Bug Fixes

* **core:** 实现 Standalone Redis 连接池超时自愈与 TCP 抗黑洞加固 ([16cac56](https://github.com/jjdufu/mazbri/commit/16cac56736323041459f0b2f9a1f42ef1334baa0))

## [0.7.17](https://github.com/jjdufu/mazbri/compare/v0.7.16...v0.7.17) (2026-12-10)


### Performance Improvements

* **core,gateway,bypass,ci:** 落地访问日志独立线程直写与 Release fat-LTO/x86-64-v3 编译优化 ([1ac4408](https://github.com/jjdufu/mazbri/commit/1ac440846abdf819f9ab77299461cf902a4cd608))
* **gateway,bypass,billing,mgmt:** 落地 v0.7.16 高负载性能优化与单事务快照对账 ([a41890c](https://github.com/jjdufu/mazbri/commit/a41890c417b657022fe4d78a7ffa38ffd5f040d1))

## [0.7.16](https://github.com/jjdufu/mazbri/compare/v0.7.15...v0.7.16) (2026-12-09)


### Performance Improvements

* **core,gateway,billing,mgmt,analytics,web:** 实施无损高负载全链路性能治理与多级账单预聚合 ([0a550b7](https://github.com/jjdufu/mazbri/commit/0a550b730e28d0333f693494bf5f600f3506e76d))

## [0.7.15](https://github.com/jjdufu/mazbri/compare/v0.7.14...v0.7.15) (2026-12-09)


### Performance Improvements

* **gateway,mgmt,libs:** 拆分客户端读包耗时、重构回调订阅全量快照并新增高余额闲置幂等保活 ([f2da628](https://github.com/jjdufu/mazbri/commit/f2da628caf0c5a2a37921687cb9e672f8b7c7948))

## [0.7.14](https://github.com/jjdufu/mazbri/compare/v0.7.13...v0.7.14) (2026-12-09)


### Features

* **web:** 优化链路耗时归因、详情页布局、抽屉卡片与系统设置排版 ([3723afd](https://github.com/jjdufu/mazbri/commit/3723afd808ecee1fe4f61232d6c47cfd90384ff3))


### Bug Fixes

* **backend:** 优化网关余额/租户缓存路径、修复 ClickHouse 别名遮蔽并清理冗余文档 ([c5d2180](https://github.com/jjdufu/mazbri/commit/c5d2180a1c865c3209654164463cc32161e666ce))

## [0.7.13](https://github.com/jjdufu/mazbri/compare/v0.7.12...v0.7.13) (2026-12-09)


### Bug Fixes

* **gateway:** 回调订阅缓存代次变更后强制单飞刷新而非返回过期订阅 ([1fdf823](https://github.com/jjdufu/mazbri/commit/1fdf8234146aa4cf44ce74fb2f41ae706e965f67))

## [0.7.12](https://github.com/jjdufu/mazbri/compare/v0.7.11...v0.7.12) (2026-12-08)


### Performance Improvements

* **gateway,product,cache,core,bypass,mgmt:** 收敛网关热路径缓存 SWR、连接池护栏、零扫描透传与访问日志去重 ([5e2ce5c](https://github.com/jjdufu/mazbri/commit/5e2ce5c4692faf6d0a2c4fa0c40465d4a63fd3e9))

## [0.7.11](https://github.com/jjdufu/mazbri/compare/v0.7.10...v0.7.11) (2026-12-08)


### Features

* **gateway,bypass,billing,analytics,mgmt,cert,cache,web:** 全栈统一治理、链路压平与高并发热路径优化 ([14af876](https://github.com/jjdufu/mazbri/commit/14af876a419d34b29d38c3e8f1adc88fc1fe715a))


### Bug Fixes

* **deps:** 升级 serde_json 至 1.0.157 修复 RUSTSEC-2026-0649/0650/0659 ([4d8960b](https://github.com/jjdufu/mazbri/commit/4d8960bf99c0c42c1021940d7e89b3dd204e5f44))

## [0.7.10](https://github.com/jjdufu/mazbri/compare/v0.7.9...v0.7.10) (2026-12-08)


### Bug Fixes

* **gateway,core,analytics:** 修复防重放重试误判 409 与高吞吐查询超时，折叠 nonce 桶并提速分析链路 ([6896d22](https://github.com/jjdufu/mazbri/commit/6896d2263a239eb3695f6c385525b1655dbcb984))

## [0.7.9](https://github.com/jjdufu/mazbri/compare/v0.7.8...v0.7.9) (2026-12-07)


### Features

* **gateway,bypass,analytics,cert,web:** 优化数据面缓存防雪崩与非阻塞欠费复检，完善节点 RED 能力矩阵 ([56161cf](https://github.com/jjdufu/mazbri/commit/56161cfd1cc82dd85467afec08477b70c7711643))

## [0.7.8](https://github.com/jjdufu/mazbri/compare/v0.7.7...v0.7.8) (2026-12-07)


### Features

* **billing,gateway,auth,mgmt,analytics,web,ci:** 完成八步全栈重构、计费原子直入账、数据面密封与安全边界治理 ([4b55ff7](https://github.com/jjdufu/mazbri/commit/4b55ff78a03cf30e9c4541593ff4206590d266ce))


### Bug Fixes

* **ci:** 改为 SHA-256 校验直装 actionlint v1.7.12（taiki-e/install-action 仅装 cargo-deny） ([f6e0d96](https://github.com/jjdufu/mazbri/commit/f6e0d96076f0ba51e53054afbed1e2cbe4466430))

## [0.7.7](https://github.com/jjdufu/mazbri/compare/v0.7.6...v0.7.7) (2026-12-07)


### Features

* **ops,gateway,billing,web:** 落地阶段日志下线、存储与账单批处理瘦身及监控大盘查询合并治理 ([adf36f9](https://github.com/jjdufu/mazbri/commit/adf36f9ff936bdcfacc3bdeabc70dfde9afba8e4))

## [0.7.6](https://github.com/jjdufu/mazbri/compare/v0.7.5...v0.7.6) (2026-12-05)


### Features

* **ops,gateway,billing,web:** 落地 OTel 链路迁入 ClickHouse、1000+ QPS 高并发全链路扩容与稳定性治理 ([037ec93](https://github.com/jjdufu/mazbri/commit/037ec93ed36bb4e4956802122912184631d618c8))


### Bug Fixes

* **ci:** 修复 mazbri-libs 锁文件、严格 clippy 告警与同步更新相关单元测试 ([3abd7c3](https://github.com/jjdufu/mazbri/commit/3abd7c30aac2a7229f0889547e087980f46986e5))

## [0.7.5](https://github.com/jjdufu/mazbri/compare/v0.7.4...v0.7.5) (2026-12-04)


### Features

* **callback:** 支持网关回调 SSRF 配置、订阅变更即时失效、连续排空与软停用保留投递日志 ([c6013c5](https://github.com/jjdufu/mazbri/commit/c6013c5877881af861f054f4d968ebe023c892cb))

## [0.7.4](https://github.com/jjdufu/mazbri/compare/v0.7.3...v0.7.4) (2026-12-03)


### Features

* **ops,web:** 落地节点设施多节点适配、全站列表排序分页与弹窗排布统一 ([#103](https://github.com/jjdufu/mazbri/issues/103)) ([260879a](https://github.com/jjdufu/mazbri/commit/260879a210139db80b13a96b85860a63dc74876c))

## [0.7.3](https://github.com/jjdufu/mazbri/compare/v0.7.2...v0.7.3) (2026-12-02)


### Features

* **webui,analytics:** 优化租户详情、主题对比度、调用耗时折线、确认拦截与系统设置整合 ([d3896c2](https://github.com/jjdufu/mazbri/commit/d3896c24b964eeb30e57d2fa4da92985239b81f3))
* **webui,mgmt:** 迁移MFA名称至个人安全抽屉、重排安全策略并全站统一末尾刷新按钮与InfoHint ([de23bbd](https://github.com/jjdufu/mazbri/commit/de23bbde8d0cc89a3624b00f6c2d671a46fd69ba))
* **webui:** 优化平台设置单行排版与默认展开、列表不足20行隐藏分页及全站离线微动效 ([264c9ff](https://github.com/jjdufu/mazbri/commit/264c9ff74b583a81a6a635613a1edda6cc4b7166))
* **webui:** 全站提示收敛至 info 图标悬停点击并统一免代码工作台主题体系 ([4ebe46b](https://github.com/jjdufu/mazbri/commit/4ebe46b0f26ae7e395195b9ec6d52ced7c1cb4a2))
* **webui:** 统一租户新建弹窗、安全接入与限流缓存页视觉排版 ([bb64d4e](https://github.com/jjdufu/mazbri/commit/bb64d4e41ab516b9f502a6f21014b13e0f0c774a))
* **webui:** 重构租户详情五页签双栏弱细线排版并全站统一底部悬浮保存栏 ([df1b586](https://github.com/jjdufu/mazbri/commit/df1b586685e37e63a13e14b36168b85c50e9652a))


### Bug Fixes

* **web,mgmt:** 统一全站弹窗抽屉开关列轴线对齐并移除调用链路无用响应列 ([b7fb141](https://github.com/jjdufu/mazbri/commit/b7fb1417eea0af4e80224c06f9eaf209c729643a))
* **webui:** 收敛产品授权配置弹窗尺寸、统一列表流式分页并限制下拉菜单滚动高度 ([8fd13c5](https://github.com/jjdufu/mazbri/commit/8fd13c5d6f5a2f381fff29bd197dd790cd808aa2))
* **workbench:** 修正预填占位行为、区分发布与发送主色并全面去边框化 ([d8f5b28](https://github.com/jjdufu/mazbri/commit/d8f5b289853ac48339feab990da8815fee60bb5d))

## [0.7.2](https://github.com/jjdufu/mazbri/compare/v0.7.1...v0.7.2) (2026-11-30)


### Features

* **webui,mgmt:** 重构列表排版与无边框详情体系并扁平化租户详情页 ([79d4c46](https://github.com/jjdufu/mazbri/commit/79d4c46542f31be3e2c0898f8f61e29598c918b0))

## [0.7.1](https://github.com/jjdufu/mazbri/compare/v0.7.0...v0.7.1) (2026-11-29)


### Features

* **observability,webui,analytics,gateway:** 统一调用日志微秒级耗时并重构链路详情页为运营友好三视图 ([0a6949c](https://github.com/jjdufu/mazbri/commit/0a6949cc236a48209679db0430071804a1a14f14))
* **webui,analytics:** 升级工作台视觉与顶栏标题布局、统一 20 行分页并隔离基础设施容器指标 ([8ed0467](https://github.com/jjdufu/mazbri/commit/8ed0467de50d3bd7ebe371f16a1bdd332be8de9e))

## [0.7.0](https://github.com/jjdufu/mazbri/compare/v0.6.8...v0.7.0) (2026-11-28)


### ⚠ BREAKING CHANGES

* **webui,crypto,gateway,mgmt:** 传输加密信封、HKDF 派生盐与租户密钥 AAD 移除 key_version 分层，收敛为单租户唯一主密钥并更名默认推荐套件为 suite/aes-256-gcm；移除废弃的 request-keys / request_binding / signature_version 模块与配置；WebUI 移除旧 /ops/runtime 路由并拆分为 /ops/nodes、/ops/infra 与 /ops/pipeline。

### Features

* **webui,crypto,gateway,mgmt:** 完成 WebUI React 19 架构全面迁移与无版本单密钥协议重构 ([f6143c4](https://github.com/jjdufu/mazbri/commit/f6143c4b72beb68e7b1a6c6862593b6dedf3ea20))

## [0.6.8](https://github.com/jjdufu/mazbri/compare/v0.6.7...v0.6.8) (2026-11-27)


### Features

* **tenants:** 重构租户列表与详情页排版并同步 WebUI 文档与 AOCI 认知索引 ([#97](https://github.com/jjdufu/mazbri/issues/97)) ([1f15ec8](https://github.com/jjdufu/mazbri/commit/1f15ec8b707c4d62f2bb1f5991cacc8188b9caf1))

## [0.6.7](https://github.com/jjdufu/mazbri/compare/v0.6.6...v0.6.7) (2026-11-27)


### Features

* Step 07 免代码工作台紧凑屏自适应、WCAG AA 校准与安全策略单事务保存 ([1e527bd](https://github.com/jjdufu/mazbri/commit/1e527bd07fc1fb6a91b38fc48e0ca42b81d65ad7))
* **web:** Step 05 航空暗舱态势首屏降噪、基数感知 KPI 栅格与告警语义收敛 ([936acc0](https://github.com/jjdufu/mazbri/commit/936acc029eeb1f485386c2f333cdbd4da654a752))
* **web:** Step 06 轻量实体身份顶栏、状态圆点统一、草稿箱 RBAC 门控与租户详情精修 ([a01fb95](https://github.com/jjdufu/mazbri/commit/a01fb95a1e9f3b30479f34021b19c5b7be0e39a6))
* **web:** Step 08 无损双语热切、顶栏身份角色胶囊、异常页自愈与架构适应度门禁 ([546c1b6](https://github.com/jjdufu/mazbri/commit/546c1b62fb872cd0297b5f5c077a7b1022661178))


### Bug Fixes

* **auth,config-center,audit:** [Step 01/08] 收敛 Step-up MFA 前置门卫、多阶段登录审计与配置中心分页版本 ([cd57767](https://github.com/jjdufu/mazbri/commit/cd57767bfe7ae9efbccd20c933206638b3e2dc73))
* **billing,ops,format:** [Step 03/08] 修复租户充退分元量纲错位、升级微元格式化原语与校准 SLO/柱图/运行指标 ([7d218e2](https://github.com/jjdufu/mazbri/commit/7d218e294de49c0ff145ca980f275d0f0e3f2221))
* **ops,analytics,traces:** [Step 02/08] 统一全链路东八区墙钟、修复 ClickHouse 列别名遮蔽与链路瀑布图对齐 ([9353c5d](https://github.com/jjdufu/mazbri/commit/9353c5dafe88746b97487b557af889b6482da524))
* **table,theme,ui:** [Step 04/08] 解锁自适应列宽钳制、打通分页总数透传、收敛唯一同步主题内核与行内降噪 ([a9c3cf4](https://github.com/jjdufu/mazbri/commit/a9c3cf4639e963b2a85533ac63440d4b9321a9a4))

## [0.6.6](https://github.com/jjdufu/mazbri/compare/v0.6.5...v0.6.6) (2026-11-26)


### Features

* **traces,gateway:** 精细化全阶段嵌套链路追踪、热路径时延收敛与控制面 WebUI 治理方案 ([#94](https://github.com/jjdufu/mazbri/issues/94)) ([8961c44](https://github.com/jjdufu/mazbri/commit/8961c445ad88edb75ceb2db27a2de8e77743781d))

## [0.6.5](https://github.com/jjdufu/mazbri/compare/v0.6.4...v0.6.5) (2026-11-25)


### Bug Fixes

* **security:** 完成全仓代码审计八步第一性原理治理、Redis 连接池保活与 AOCI 认知基线 ([#92](https://github.com/jjdufu/mazbri/issues/92)) ([1493f2f](https://github.com/jjdufu/mazbri/commit/1493f2fa62bd27d17309fdcdad09221fe5d19db3))

## [0.6.4](https://github.com/jjdufu/mazbri/compare/v0.6.3...v0.6.4) (2026-11-24)


### Bug Fixes

* **gateway:** 完成双容器热路径延迟优化与全协议 SSRF 闭环 ([#90](https://github.com/jjdufu/mazbri/issues/90)) ([6467519](https://github.com/jjdufu/mazbri/commit/64675192fb023179c12a36504ee49dc869336448))

## [0.6.3](https://github.com/jjdufu/mazbri/compare/v0.6.2...v0.6.3) (2026-11-24)


### Bug Fixes

* **gateway:** 优化网关与透明出站代理热路径吞吐、阶段计时精度及链路采样 ([#88](https://github.com/jjdufu/mazbri/issues/88)) ([0d892b5](https://github.com/jjdufu/mazbri/commit/0d892b5bf2383e645cfb403683688392f55d09ee))

## [0.6.2](https://github.com/jjdufu/mazbri/compare/v0.6.1...v0.6.2) (2026-11-22)


### Features

* **workbench:** 重构免代码全屏多标签工作台并补全退出拦截与全局蓝色主题 ([#86](https://github.com/jjdufu/mazbri/issues/86)) ([3feab68](https://github.com/jjdufu/mazbri/commit/3feab688221343ecd247e73b54580deec95f9520))

## [0.6.1](https://github.com/jjdufu/mazbri/compare/v0.6.0...v0.6.1) (2026-11-21)


### Bug Fixes

* **deps:** 升级 jsonwebtoken 10 -&gt; 12 与 base64 0.22 -&gt; 0.23 并拦截网关空密钥 ([60082dc](https://github.com/jjdufu/mazbri/commit/60082dc49e1d44e362d827ad7b407445593573e7))

## [0.6.0](https://github.com/jjdufu/mazbri/compare/v0.5.4...v0.6.0) (2026-11-18)


### ⚠ BREAKING CHANGES

* **gateway,bypass,core:** 上游调用日志正确性与维度补齐：配置未命中不再记假 502、重试按台账计数、Envoy 标准 response flags 与 error_source、上游流水号与调用方 API Key 入日志、出站 UA 改为 reqwest
* **core,service,gateway:** 请求标识与追踪协议：响应回写 X-Request-Id、入站请求 ID 校验替换、traceparent 采样标志如实回写

### Features

* **analytics,mgmt,web:** 调用监控返回并展示错误来源、重试、API Key 与上游流水号 ([deced65](https://github.com/jjdufu/mazbri/commit/deced6537bf47a218d62908ccd6bf83dd7a94759))
* **billing,core,gateway,product,mgmt:** 计费 / 交互事件 / 产品等应用层主键改为 UUIDv7 ([68873c1](https://github.com/jjdufu/mazbri/commit/68873c122e489b951c4be8eff27fb61424e1a210))
* **core,service,gateway:** 本服务签发的请求流水号改为 UUIDv7 ([64d6e6a](https://github.com/jjdufu/mazbri/commit/64d6e6aee020ca207988547743482b115935c224))
* **core,service,gateway:** 请求标识与追踪协议：响应回写 X-Request-Id、入站请求 ID 校验替换、traceparent 采样标志如实回写 ([badb2fd](https://github.com/jjdufu/mazbri/commit/badb2fd477960bd0e2a04b647ef0970eeae8d8a7))
* **gateway,bypass,runtime:** 阶段日志维度补齐，bypass 输出出站阶段日志 ([9db1241](https://github.com/jjdufu/mazbri/commit/9db1241704f0096e92430633ba0cd5c7d40e5e94))
* **gateway:** 限流配额响应头：按 IETF RateLimit 草案回写 RateLimit-Policy / RateLimit ([5e0274b](https://github.com/jjdufu/mazbri/commit/5e0274b71e948adb5f79c145c2497252a702eaaf))


### Bug Fixes

* **gateway,bypass,core:** 上游调用日志正确性与维度补齐：配置未命中不再记假 502、重试按台账计数、Envoy 标准 response flags 与 error_source、上游流水号与调用方 API Key 入日志、出站 UA 改为 reqwest ([514faf2](https://github.com/jjdufu/mazbri/commit/514faf27f32eb7a3490a0db8d357f10c544ae62e))

## [0.5.4](https://github.com/jjdufu/mazbri/compare/v0.5.3...v0.5.4) (2026-11-15)


### Bug Fixes

* **web,mgmt:** 修复配置中心首次批量导入 TOML/ZIP 404 报错并统一四字导航命名 ([dd4019d](https://github.com/jjdufu/mazbri/commit/dd4019d5114d9e22bb956edaa8064bc34b0ace89))
* **web,mgmt:** 修复配置中心首次批量导入 TOML/ZIP 404 报错并统一四字导航命名 ([77cd925](https://github.com/jjdufu/mazbri/commit/77cd925d12bbb2f93cc892bb65d54ebb01218cd5))

## [0.5.3](https://github.com/jjdufu/mazbri/compare/v0.5.2...v0.5.3) (2026-11-14)


### Bug Fixes

* **core,mgmt,auth,gateway:** 移除 route_sync_metadata 热升级补种兼容层，收敛至 init-dbs 单真源 ([ad0b5c4](https://github.com/jjdufu/mazbri/commit/ad0b5c44297dc0fac934fd181c15397c7dbc46e5))
* **core,mgmt,auth,gateway:** 移除 route_sync_metadata 热升级补种兼容层，收敛至 init-dbs 单真源 ([1e758ac](https://github.com/jjdufu/mazbri/commit/1e758aca234af02ec883fce40a70fc5dc6508fc9))

## [0.5.2](https://github.com/jjdufu/mazbri/compare/v0.5.1...v0.5.2) (2026-11-14)


### Features

* **admin:** 完成管理后台 16 步 UI/UX 重构、架构收敛与全链路审计闭环 ([937baf8](https://github.com/jjdufu/mazbri/commit/937baf8b3a4eca9d21b79ff184a6d3347892aed8))
* **web,mgmt,analytics,core,service:** [Step 09/16] 整合调用与分布式链路视图并根治探针噪音与瀑布流越界 ([98366bf](https://github.com/jjdufu/mazbri/commit/98366bf89c2d675620e192bc8c5e408bbc2a77bb))
* **web,mgmt,analytics,core,service:** [Step 10/16] 重构运行指标与服务详情并修复连接池虚高负载与告警分页 ([ad6f62a](https://github.com/jjdufu/mazbri/commit/ad6f62a184aa88b3a9109ae25982ec241c26b0be))
* **web,mgmt,analytics:** [Step 04/16] 收敛总览与经营概览入口并补齐零调用分页及小时成本自动结算 ([ce113a8](https://github.com/jjdufu/mazbri/commit/ce113a82b7c64fb73c0b661385446b284eb2d674))
* **web,mgmt,auth,gateway:** [Step 05/16] 重构租户详情页壳并补齐密钥归属隔离、无损轮换与真服务端分页 ([a364ebc](https://github.com/jjdufu/mazbri/commit/a364ebcb9afe4a4a81b19bd8ee75966df5229e45))
* **web,mgmt,cert:** [Step 13/16] 重构证书管理抽屉与按需私钥提权并根除客户端全量拉库 ([67c7a61](https://github.com/jjdufu/mazbri/commit/67c7a617eb1a455884600e9763127e2dd080bc84))
* **web,mgmt,cert:** [Step 14/16] 治理审计日志轮询自刷屏噪音并重构详情宽抽屉与跨服务关联展示 ([1de95eb](https://github.com/jjdufu/mazbri/commit/1de95eb2b8f3c2cb51554917d590b72bc970e4f1))
* **web,mgmt,cert:** [Step 15/16] 重构配置中心按需MFA脱敏与核心防删护栏并修复编辑弹窗及版本历史抽屉 ([8ccdf9d](https://github.com/jjdufu/mazbri/commit/8ccdf9def1faeebe3045c365c9b9c3bc267d97af))
* **web,mgmt,core,runtime:** [Step 16/16] 重构免代码接入工作台交互、供应商无损反开与鉴权密钥仓解耦 ([5075363](https://github.com/jjdufu/mazbri/commit/5075363c7832c0d3574c8c0c2fabb686b01ea122))
* **web,mgmt,product:** [Step 06/16] 重构产品详情 3-Tab 壳层并修复编码预占复用与真服务端分页 ([89ff002](https://github.com/jjdufu/mazbri/commit/89ff0022092fcba457dac845c75204a022923059))
* **web,mgmt:** [Step 07/16] 收敛上游供给通道抽屉弹窗并重构微服务接入与回调订阅 ([c0a50c2](https://github.com/jjdufu/mazbri/commit/c0a50c2d6a9002582ed9b454a86aad5582616b6e))
* **web,mgmt:** [Step 08/16] 收敛账单与对账三视图并迁移计费管道监控与根治壳套壳 ([c9e2e10](https://github.com/jjdufu/mazbri/commit/c9e2e10b014d501242285cac782c8007540e01de))
* **web,mgmt:** [Step 11/16] 解耦个人安全抽屉与重构平台设置三标签并下线运行时外观接口 ([7e17cfb](https://github.com/jjdufu/mazbri/commit/7e17cfbec475e6d8318ca6cea148e4d7495cd130))
* **web,mgmt:** [Step 12/16] 重构用户管理单页抽屉闭环并修复编辑启停契约与密码重置交互 ([f85c5a5](https://github.com/jjdufu/mazbri/commit/f85c5a549e79a32f003dddaabbff4ae95585cfdc))


### Bug Fixes

* **web,mgmt,cert,core:** 闭环收口管理后台 16 步重构审计尾项、边界缺陷与冗余死代码 ([5f6ee5d](https://github.com/jjdufu/mazbri/commit/5f6ee5df64f6d7198eb556d6bf37ddb3c1114497))
* **web,mgmt:** [Step 01/16] 废除 1200px 定宽容器并修复自适应列宽与表格弹性高度 ([8b81dd4](https://github.com/jjdufu/mazbri/commit/8b81dd4e4fe79d833235d4bd9b5f892a9a7a0f68))
* **web,mgmt:** [Step 02/16] 解耦个人亮暗主题偏好并根治路由与监控并发请求风暴 ([995c8a7](https://github.com/jjdufu/mazbri/commit/995c8a7e4bc81ec490a4d93f5d25dcf71834eae3))
* **web,mgmt:** [Step 03/16] 清零暗黑模式硬编码色值并规范化 ECharts 主题与单位体系 ([5c9242e](https://github.com/jjdufu/mazbri/commit/5c9242e0805932d106ce0acd82e578657767be50))

## [0.5.1](https://github.com/jjdufu/mazbri/compare/v0.5.0...v0.5.1) (2026-11-11)


### Bug Fixes

* **web:** 复制失败不再弹手动复制框，改为一条错误提示 ([#75](https://github.com/jjdufu/mazbri/issues/75)) ([1734515](https://github.com/jjdufu/mazbri/commit/1734515f1fd776689ac4c57ef3d8562f95e541b1))

## [0.5.0](https://github.com/jjdufu/mazbri/compare/v0.4.0...v0.5.0) (2026-11-11)


### ⚠ BREAKING CHANGES

* **analytics,web:** AlertingConfig 拒绝未知键，旧渲染配置若仍含 console_base_url 会导致 analytics 启动失败，发版后须重新渲染配置。webhook 接收方若依赖 payload 里的 console_url 字段需同步调整。

### Code Refactoring

* **analytics,web:** 告警通知去掉管理台链接，管理端断网提示去重并统一按钮复制 ([94db019](https://github.com/jjdufu/mazbri/commit/94db0199fca918f99ba1347aaf7943f69577d463))

## [0.4.0](https://github.com/jjdufu/mazbri/compare/v0.3.10...v0.4.0) (2026-11-09)


### ⚠ BREAKING CHANGES

* **runtime,bypass,gateway,mgmt,web:** proto InvokeResponse / ProbeInvokeResponse 新增字段，gateway、bypass、mgmt 须同批发布与回滚；认证失效最终失败由透传上游 4xx 改为 502/E5021 且不计费；RuntimeLimits 更名为 RuntimeOptions；auth_flow / egress.auth 新增 invalidation 字段，前后端须同版本；部署需新增 bypass [upstream] 与 mgmt-bootstrap [connector_probe.runtime] 配置键。

### Features

* **runtime,bypass,gateway,mgmt,web:** 上游认证失效自动换票重试一次与 WS 陈旧连接自愈，认证被拒统一 502/E5021 不计费 ([#71](https://github.com/jjdufu/mazbri/issues/71)) ([4f26c70](https://github.com/jjdufu/mazbri/commit/4f26c70a116780df99bb4726aaa64d0892d6355d))

## [0.3.10](https://github.com/jjdufu/mazbri/compare/v0.3.9...v0.3.10) (2026-11-09)


### Bug Fixes

* **bypass,mgmt:** 管理探针改用共享契约并修复试运行误报 BYPASS_UNAVAILABLE ([#69](https://github.com/jjdufu/mazbri/issues/69)) ([5d756a6](https://github.com/jjdufu/mazbri/commit/5d756a6270ec2982ef1cfe56def85e0e17990407))

## [0.3.9](https://github.com/jjdufu/mazbri/compare/v0.3.8...v0.3.9) (2026-11-09)


### Bug Fixes

* **mgmt,web:** 统一全站布局与表格工具栏规范、搜索筛选及 MFA 账户安全体验 ([#67](https://github.com/jjdufu/mazbri/issues/67)) ([0cc205e](https://github.com/jjdufu/mazbri/commit/0cc205ecc3c1ce636b16e8457bd2993f18a2172e))

## [0.3.8](https://github.com/jjdufu/mazbri/compare/v0.3.7...v0.3.8) (2026-11-07)


### Features

* **ops,web:** 运维中心与公共外壳规范化重构及真分页治理 ([#65](https://github.com/jjdufu/mazbri/issues/65)) ([2efc5f1](https://github.com/jjdufu/mazbri/commit/2efc5f1880bff97350c7ca6b3956eaf44eb67bd6))

## [0.3.7](https://github.com/jjdufu/mazbri/compare/v0.3.6...v0.3.7) (2026-11-07)


### Bug Fixes

* **web:** 精简管理端文案并修正运维页面说明展示 ([d5d276f](https://github.com/jjdufu/mazbri/commit/d5d276f72cfe8e61775bb5947f325392481a2b90))

## [0.3.6](https://github.com/jjdufu/mazbri/compare/v0.3.5...v0.3.6) (2026-11-06)


### Features

* **web:** 运维控制台按新信息架构发版 ([#61](https://github.com/jjdufu/mazbri/issues/61)) ([c772ef4](https://github.com/jjdufu/mazbri/commit/c772ef4871b7e86596d28677741c2f3970c332f9))

## [0.3.5](https://github.com/jjdufu/mazbri/compare/v0.3.4...v0.3.5) (2026-11-06)


### Features

* **crypto:** 增加 SM2 预计算表启动预热 ([0952be8](https://github.com/jjdufu/mazbri/commit/0952be8d4665e648733ecfbe3eb5db11dc41723f))


### Bug Fixes

* **gateway:** ready 前预热 SM2 并将请求绑定验签移出 tokio worker ([be919c9](https://github.com/jjdufu/mazbri/commit/be919c920b6ed1ed5671c1da49926218195cc685))
* **gateway:** SM2 冷启动预热并将验签移出 tokio worker ([d71fbf4](https://github.com/jjdufu/mazbri/commit/d71fbf4b0cb0ba2375b0bc4daeefb1078180964a))

## [0.3.4](https://github.com/jjdufu/mazbri/compare/v0.3.3...v0.3.4) (2026-11-06)


### Bug Fixes

* **billing:** 用量事件改为有界队列加后台批量写入，响应路径不再同步 produce ([9bf006c](https://github.com/jjdufu/mazbri/commit/9bf006c985b361b6368e08762d7abc5e55e860a4))
* **cache:** resolve_config 单元测试不再连接本地 Redis ([63b8d25](https://github.com/jjdufu/mazbri/commit/63b8d2503d58470a007d8661afc244e2fa0985f7))
* **gateway,cache:** 缓存关闭时跳过 RPC，配置查询加内存缓存和短超时 ([600d35d](https://github.com/jjdufu/mazbri/commit/600d35dde747cfb40029546ae874b7279ff95558))
* **observability:** upstream_ms 改为纯上游耗时并补充分段字段与真实 span ([7a77d0b](https://github.com/jjdufu/mazbri/commit/7a77d0bf56477759cde94d4b9bf026d853543fc7))
* **product,gateway:** 用 cache_configs 填充产品快照 cache_enabled ([6373cae](https://github.com/jjdufu/mazbri/commit/6373cae5ec628acf87761e63c17a918353ce91c7))
* **tls:** 内部 tarpc 连接在握手前开启 TCP_NODELAY ([26a7df8](https://github.com/jjdufu/mazbri/commit/26a7df892e6167a4951ce26d85955deff1a839d2))
* 降低内部 tarpc 时延并按 cache_configs 填充 cache_enabled ([3b6501b](https://github.com/jjdufu/mazbri/commit/3b6501bee0ed41774a5e43b9b5c063309f66af01))

## [0.3.3](https://github.com/jjdufu/mazbri/compare/v0.3.2...v0.3.3) (2026-11-05)


### Features

* **analytics:** 总览改为显式时间窗 + 统一组件健康清单 ([e69a737](https://github.com/jjdufu/mazbri/commit/e69a73702e485f22be5520ad57d96ca9fa41699d))
* **mgmt:** 总览/异常按时间窗透传，产品名录与平台规模替换旧接口 ([adadb01](https://github.com/jjdufu/mazbri/commit/adadb0125cef7ec3752effe4a36386cefd8be68e))
* **web:** 共享卡片组件与 zh/en 文案统一 ([0d22090](https://github.com/jjdufu/mazbri/commit/0d220908c954646c5a7c621f925d5690437b66a4))
* **web:** 总览数据层对齐新接口（显式时间窗、组件健康、产品名录） ([68ae67c](https://github.com/jjdufu/mazbri/commit/68ae67c92999ef05a111487d1f30a709f9f50fe7))
* **web:** 按方案 B 重做运营总览（全局筛选栏 + 四个分区） ([829972e](https://github.com/jjdufu/mazbri/commit/829972e6f7d0fb36e927d90478b314b0d58c7f87))
* **web:** 运营总览方案 B 重做、统一组件健康清单与并排卡片等高 ([2b295f8](https://github.com/jjdufu/mazbri/commit/2b295f82de4b5ccb17c97170c547055dce3fd383))


### Bug Fixes

* **analytics:** 产品排行按时间窗选分钟/小时聚合，仅返回当前窗有调用的产品 ([75b2ec1](https://github.com/jjdufu/mazbri/commit/75b2ec175ec87b470f2ea59ab3de02ab699a9353))
* **web:** 大屏复用总览口径与组件健康清单 ([8fb6e1a](https://github.com/jjdufu/mazbri/commit/8fb6e1a1fdbb418105a3c47c5b33cd785c831f4f))
* **web:** 并排卡片统一等高，消除短卡下方空白 ([3365a77](https://github.com/jjdufu/mazbri/commit/3365a77fc73fab751982a8b95010c529d45f1c4a))
* **web:** 证书详情状态说明、链路详情右栏改为粘性侧栏 ([c58d200](https://github.com/jjdufu/mazbri/commit/c58d2006e3db12b124851f5fe36bfc69a339a878))

## [0.3.2](https://github.com/jjdufu/mazbri/compare/v0.3.1...v0.3.2) (2026-11-05)


### Features

* **mgmt:** 账号安全 RBAC 收敛与控制面板设置页统一双列布局 ([c4e0218](https://github.com/jjdufu/mazbri/commit/c4e02181b1ae4f43e3af9aad3de8070f2bfa040d))


### Bug Fixes

* **mgmt,web:** 账号安全页 RBAC 收敛与控制面板入口 ([9ce1b70](https://github.com/jjdufu/mazbri/commit/9ce1b70760c243025a454b454f929812f7a92c88))
* **mgmt,web:** 隐藏 MFA 步进免认证时长展示 ([ebfeb04](https://github.com/jjdufu/mazbri/commit/ebfeb04d5d82689a7ea1d19fe042c6642bac7d6a))
* **web:** 合并「最大登录尝试」与「锁定阈值」，只保留生效的 password_policy 设置 ([831b6e8](https://github.com/jjdufu/mazbri/commit/831b6e8f681064b7bc05f0a4f635be17a2096eef))
* **web:** 类别状态只保留已验证/未验证 ([d8ceb29](https://github.com/jjdufu/mazbri/commit/d8ceb296efbd149e6953044d77200b267ec4a606))
* **web:** 账号安全页去掉 MFA 步进类别面板 ([65fcf68](https://github.com/jjdufu/mazbri/commit/65fcf682f0bf12acca8c536129eac36d6fb03884))
* **web:** 账号安全页按方案 A 全页单列重构 ([b1f4754](https://github.com/jjdufu/mazbri/commit/b1f475470c9f33f69b32925c13ee8c1f5dfbe8a0))

## [0.3.1](https://github.com/jjdufu/mazbri/compare/v0.3.0...v0.3.1) (2026-11-05)


### Bug Fixes

* **web:** 上游接入成功页去掉网关 curl 示例 ([41d7dd2](https://github.com/jjdufu/mazbri/commit/41d7dd2bd6c9e3d4487326cb54a1858875024193))
* **web:** 上游接入成功页去掉网关 curl 示例 ([f1305b6](https://github.com/jjdufu/mazbri/commit/f1305b67a432c3e0f6582f90a1d11733493e7ea1))

## [0.3.0](https://github.com/jjdufu/mazbri/compare/v0.2.20...v0.3.0) (2026-11-04)


### ⚠ BREAKING CHANGES

* **workbench:** 工作台 business/live 试调改走 mgmt→bypass 隔离管理探针 HTTP（默认 :8890 + 共享 mgmt_probe_token），不经 gateway 计费、不给 mgmt 发 mTLS 客户端证；require_gate 只认 probe_path=bypass_mgmt_probe。同分支另含 job_poll submit-only、ws_unary 连接池硬并发等破坏性变更，见 CHANGELOG Unreleased。

### Bug Fixes

* **upstream-runtime:** http_envelope 加密接线测补齐 wrap/unwrap ([5f59d55](https://github.com/jjdufu/mazbri/commit/5f59d55d921cded3213ad23e947a63b0709b960b))
* **upstream-runtime:** http_envelope 测 unwrap 对齐 capture 响应 $.v ([4826d2b](https://github.com/jjdufu/mazbri/commit/4826d2b939cee98d5068cedd15fd454372357419))
* **web:** drafts 导入/导出/删除角色展开为可变数组以过 TS ([0a3493f](https://github.com/jjdufu/mazbri/commit/0a3493f7e056ffcea1e1a762bf696a3cfe2a7df4))


### Code Refactoring

* **workbench:** 试调改走 bypass 隔离管理口+共享 token（破坏性） ([987aed4](https://github.com/jjdufu/mazbri/commit/987aed4fe31bee10760bc6a41a137a022e4da05f))

## [Unreleased]

### ⚠ BREAKING CHANGES

* **workbench/probe:** 工作台 business/live 试调改走 **mgmt→bypass 隔离管理探针 HTTP**（默认 `:8890`，共享 `mgmt_probe_token`；**不**经 gateway 计费，**不**给 mgmt 发 mTLS 客户端证）。租户数据面仍为 bypass `:8888` mTLS。`require_gate` **只认** `probe_path=bypass_mgmt_probe`；历史 `RuntimeEngine` / 旧 `bypass_grpc` 记录**作废**。删除默认 Send 走 `build_connector_runtime`（engine 仅留 SSRF/`auth_only`/`transform_preview`/microservice，**probe_path=NULL 永不进 gate**）。无双门控开关。须同步 init-dbs 门控索引/COMMENT；升级后须用新路径重跑门控。

* **upstream/ws_unary:** 废除每 invoke 一次 `connect_async→一帧→close` 作为唯一路径；引入按键复用连接池 + 全局/每键硬并发（`ws_max_concurrent` / `ws_max_concurrent_per_key` / `ws_pool_max_idle_per_key` / `ws_pool_idle_ttl_secs`）。超限**失败快**，禁止无限排队与「池满回退短连」。Binary 帧仍严格失败。旧配置缺字段走 default，但行为已变（有池）。适合中低 QPS；高 QPS 请用 HTTP 适配器。

* **upstream/job_poll:** invoke 改为 submit-only（或请求级一次性 `job_poll_mode=query`），**禁止**在网关/bypass 内 sleep+轮询至终态。响应默认 `{"job_id":...}`；终态由租户轮询/回调完成。删除 Spec 字段 `poll_interval_ms`/`status_jsonpath`/`result_jsonpath`/`message_jsonpath` 与 bypass `job_poll_min_interval_ms`（`deny_unknown_fields`，旧配置需迁移）。无同步兼容开关。


## [0.2.20](https://github.com/jjdufu/mazbri/compare/v0.2.19...v0.2.20) (2026-11-04)


### Bug Fixes

* **analytics:** 运维观测 PromQL/Overview/追踪服务与删容量任务 ([16501d6](https://github.com/jjdufu/mazbri/commit/16501d688c6bd68e77b98db80740b1d61014398b))
* **mgmt:** overview 字段门控保留 analytics 的 range/instant 窗口语义 ([7da6787](https://github.com/jjdufu/mazbri/commit/7da6787512fc99446982ec2541b159ce3f1fcf81))
* **mgmt:** Overview 跟窗透传、追踪服务列表、去掉可靠性压测/容量 API ([5519030](https://github.com/jjdufu/mazbri/commit/551903086471e31cf1d215546422420609d258aa))
* **ops-ui:** 运维观测 PromQL/Overview/追踪服务与删可靠性页 ([c6ced88](https://github.com/jjdufu/mazbri/commit/c6ced88d5e018faf8e8888064df0be16bb2cf7aa))
* **web:** 删可靠性页；Dashboard「此刻」+ 跟窗 KPI；追踪服务下拉 ([eb58a7e](https://github.com/jjdufu/mazbri/commit/eb58a7ee3d8f5f1ea6d7c5ea2848242ac2ccbeaf))
* **web:** 补回误删的 opsRoutes 导出并修好可靠性路由残留语法 ([9d8d3c6](https://github.com/jjdufu/mazbri/commit/9d8d3c6372d61edc2048d67a831261743425588f))

## [0.2.19](https://github.com/jjdufu/mazbri/compare/v0.2.18...v0.2.19) (2026-11-04)


### Features

* **crypto/core/sdk:** 请求绑定支持非对称签名（rsa-v1/ecdsa-v1/ed25519-v1/sm2-v1） ([00a40a7](https://github.com/jjdufu/mazbri/commit/00a40a722735b09dfb16a4bf62ec81ecd5ed453b))
* **gateway/mgmt:** 请求绑定非对称签名落地（gateway 校验 + mgmt 公钥注册） ([5c1f749](https://github.com/jjdufu/mazbri/commit/5c1f749569a87057a044ae347401060e96b1d5f6))
* improve-0.2.18（analytics 503、租户 uuid、非对称请求绑定、协议规范） ([ab3fdbc](https://github.com/jjdufu/mazbri/commit/ab3fdbc398c4fe76635aff444c09d642f1d1913e))
* **mgmt:** 租户响应返回 uuid，产品列表支持按渠道编码筛选 ([1b68fc7](https://github.com/jjdufu/mazbri/commit/1b68fc7e3dbc358a7808418d5a244f000cd56776))
* **protocol:** 对外租户接入协议规范 + 固定测试向量 + 多语言示例；传输层 legacy 分派、mgmt 读接口副作用修复 ([70b6ba3](https://github.com/jjdufu/mazbri/commit/70b6ba365ea9e57d9580d8f3d299a06fe1886734))


### Bug Fixes

* **mgmt:** mgmt 调 analytics 的错误统一为 503/502/4xx 透传，去掉假空数据兜底 ([f420086](https://github.com/jjdufu/mazbri/commit/f420086d5b16809ccbbde304b2cc0c95b9a062a3))

## [0.2.18](https://github.com/jjdufu/mazbri/compare/v0.2.17...v0.2.18) (2026-11-03)


### Bug Fixes

* **crypto:** 租户密钥按数据算法取前缀（SM4 用 16B） ([e8c8ac9](https://github.com/jjdufu/mazbri/commit/e8c8ac95ec591aff7ff77bcf656f09de40b1bad6))
* **upstream:** DES-CBC 走 legacy 实现；OAuth 表单模板凭据 URL 编码 ([3feffc4](https://github.com/jjdufu/mazbri/commit/3feffc46e03023154d6c337de358161df6dcebab))
* **upstream:** GET 负载摊进 query；SignOnly 对 BIZ 字段做 raw 签 ([049ebf0](https://github.com/jjdufu/mazbri/commit/049ebf0d1fc3e5f9521479fb1d944fe5be06505b))
* **upstream:** 上游对接通用修复（digest-as-sign/encrypt_only、sorted_kv 推导、GET→query、DES-CBC/OAuth 编码、SM4 密钥前缀） ([c4a54bc](https://github.com/jjdufu/mazbri/commit/c4a54bc714dc9f9e9f2f7df33aa40efdce123b05))
* **upstream:** 允许 allow_insecure 下 digest-as-sign 与 encrypt_only 裸分组密码 ([9a2fa37](https://github.com/jjdufu/mazbri/commit/9a2fa37ecedd2e5702d5df1dd32e94f4500f2f44))

## [0.2.17](https://github.com/jjdufu/mazbri/compare/v0.2.16...v0.2.17) (2026-11-03)


### Features

* **mgmt:** i18n 与展示格式统一（名称·小数·状态）（step12） ([b0750ac](https://github.com/jjdufu/mazbri/commit/b0750acdb62c6453bf578ea6b9b23373e2ca1a13))
* **mgmt:** 传输加密页权限与许可证态一致（step10） ([07eb2cc](https://github.com/jjdufu/mazbri/commit/07eb2cce531f3792d659ac9d0b3ec9b4186fca9c))
* **mgmt:** 列表分页完整性与禁止假全量拉取（step05） ([fc90e28](https://github.com/jjdufu/mazbri/commit/fc90e284008482ec0c5771c2257b0ff8229c97b9))
* **mgmt:** 前端 chunk 失效硬刷新提示（step13） ([52452c3](https://github.com/jjdufu/mazbri/commit/52452c3433def7ff4463d5a997098fe2e667bd17))
* **mgmt:** 告警种子过滤与时间墙钟化（step09） ([240a182](https://github.com/jjdufu/mazbri/commit/240a1825d37af9a6dd9d4b8221b2d3d911f60b2b))
* **mgmt:** 审计噪音治理——个人偏好退出安全审计（step08） ([08037ea](https://github.com/jjdufu/mazbri/commit/08037ea0b7233e2c46dfc5ca569c0e4532bd5bec))
* **mgmt:** 对齐 RBAC 四层，去掉假 actions 与静默回首页 ([23b00ca](https://github.com/jjdufu/mazbri/commit/23b00ca542a7c4cbbba1232104db4229d69a5757))
* **mgmt:** 布局设计系统与信息架构重整（step11） ([2d4d416](https://github.com/jjdufu/mazbri/commit/2d4d416b51bb7fe457033f30397cc3a0d4be11f8))
* **mgmt:** 管理后台破坏性改造（RBAC/金额SSOT/语义/分页/布局等 step02–13） ([622b535](https://github.com/jjdufu/mazbri/commit/622b535fc4788a6c79ea79d22d773824a793f4ae))
* **mgmt:** 经营金额 SSOT（step03）— cost_status/window/租户名，禁假 100% 毛利 ([1c098c9](https://github.com/jjdufu/mazbri/commit/1c098c9f5e4b8d02afbc2b54b71932032f26f962))
* **mgmt:** 计费漏斗真实转化与账单生命周期空态（step07） ([af96bf1](https://github.com/jjdufu/mazbri/commit/af96bf1233dfa0a49db036faf8d0e9e947c4578e))
* **mgmt:** 调用/错误语义 SSOT 与瞬时 KPI 空态（step04） ([5c84bf4](https://github.com/jjdufu/mazbri/commit/5c84bf401d5a71c6344cb59befd1ff192e14b7b4))
* **mgmt:** 运维图表/TopN/时间窗统一（step06） ([622e141](https://github.com/jjdufu/mazbri/commit/622e141fdbeccf8869f690472444f856bfb8d94d))

## [0.2.16](https://github.com/jjdufu/mazbri/compare/v0.2.15...v0.2.16) (2026-11-03)


### Features

* **crypto:** step-03 非对称/国密/遗留原语落地 ([a69c014](https://github.com/jjdufu/mazbri/commit/a69c014fea145eff2e06cb7117814154e161d198))
* **crypto:** step-04 落地 TenantTransport/Upstream Profile 与命名套件 ([065a1f4](https://github.com/jjdufu/mazbri/commit/065a1f45dd01cf4be24a5f6be726ccf8d9fd6570))
* **crypto:** step-06 破坏性改写 core 传输/信封/租户密钥走 mazbri-crypto ([2f8cdcd](https://github.com/jjdufu/mazbri/commit/2f8cdcd79dd0e071dd86156c30a00cb0be7f88d3))
* **crypto:** step-07 Gateway/SDK/OpenAPI 按 Profile 破坏性封包 ([af496e0](https://github.com/jjdufu/mazbri/commit/af496e0e7dd45d33126c612cc4315fcb9a627cde))
* **crypto:** step-08 mgmt/租户传输 UI 对齐 suite 与闭集算法 ([0c312bf](https://github.com/jjdufu/mazbri/commit/0c312bfefd890d88eda62945ea96cab5c4f20d27))
* **crypto:** step-09 ChannelEgressSpec.crypto 与校验（删除 HMAC-only） ([a2e34ee](https://github.com/jjdufu/mazbri/commit/a2e34ee0e45bc4f85395b42a85d61ffac8f0ef93))
* **crypto:** 实现对称/AEAD 与摘要/MAC 原语及向量测试（step-02） ([cc46235](https://github.com/jjdufu/mazbri/commit/cc462353e2d14202fefa680f3fe279896127d309))
* **crypto:** 平台软件加解密闭集与 Profile 专项（step-01～15） ([919fb48](https://github.com/jjdufu/mazbri/commit/919fb48d34d83237b59b506a53664d8da0f0af42))
* **crypto:** 新增 mazbri-crypto 骨架与算法注册表（step-01） ([7d8f929](https://github.com/jjdufu/mazbri/commit/7d8f929faff70baba7b08c52726208d7bd6c0f7a))


### Bug Fixes

* **web:** workbench 补齐 isSuperAdmin，修复 CryptoProfileEditor 类型检查 ([f91f092](https://github.com/jjdufu/mazbri/commit/f91f092f98d3a24d020e781a9deb8a56210025b7))

## [0.2.15](https://github.com/jjdufu/mazbri/compare/v0.2.14...v0.2.15) (2026-11-03)


### Features

* **account:** step-18 平台安全策略嵌进账号安全页 ([7fd269c](https://github.com/jjdufu/mazbri/commit/7fd269c3065627c2df9aa8571ce1cfb1705392e0))
* **account:** step-19 删除控制台安全设置路由并完善账号安全摘要 ([2c098b6](https://github.com/jjdufu/mazbri/commit/2c098b688f362e78ced825cb3e132c43d3a13e4e))
* **ops-ia:** step-01 落地运维 IA 共享前后端基建 ([7a18e2b](https://github.com/jjdufu/mazbri/commit/7a18e2bae05c0fde7e48c796ccc93dc39e15e95d))
* **ops-ia:** step-02 重写运维监控一级路由骨架 ([d9a4846](https://github.com/jjdufu/mazbri/commit/d9a48464edab949eedce59b50fa3bce53713dec6))
* **ops-ia:** step-03 合并基础设施为 /ops/infra 三 Tab ([a3498c5](https://github.com/jjdufu/mazbri/commit/a3498c57be63695149189af92c1b3b199311cdbf))
* **ops:** step-04 告警中心合并为 /ops/alerts 三 Tab ([08806ad](https://github.com/jjdufu/mazbri/commit/08806ad32044f471e49bf51d663b1f4c9e21bd48))
* **ops:** step-05 计费与对账合并为 /ops/billing 两 Tab ([288e0d0](https://github.com/jjdufu/mazbri/commit/288e0d0b255751ad1b2a9b14e0c571ae9efe9aab))
* **ops:** step-06 流量与质量合并为 /ops/traffic 三 Tab ([8fb601c](https://github.com/jjdufu/mazbri/commit/8fb601c5f81ce1f71a9a09b30ece1478f4dc26b2))
* **ops:** step-07 上游健康合并为 /ops/upstream 两 Tab ([1bcaa19](https://github.com/jjdufu/mazbri/commit/1bcaa19f087346659c6c0b37463f3f9a0aed9c2c))
* **ops:** step-08 流量治理合并为 /ops/flow 两 Tab ([6f5c3a7](https://github.com/jjdufu/mazbri/commit/6f5c3a76da784c158bb9b1d3be6ec7d07f936123))
* **ops:** step-09 服务概览合并为 /ops/services 两 Tab ([d7e8930](https://github.com/jjdufu/mazbri/commit/d7e89308f6c3e49add8c3f643aa4d104b603fe07))
* **ops:** step-10 可靠性仅容量；侧栏撤异常/SLO/产品/变更 ([bc90af4](https://github.com/jjdufu/mazbri/commit/bc90af43155fa1fdcb088d477943b5d1371c5953))
* **ops:** step-11 Dashboard 裁剪占位与低价值块 ([93b38c3](https://github.com/jjdufu/mazbri/commit/93b38c3c69bf3c0eb0bd5a625ac220d86568c6f7))
* **ops:** step-12 Dashboard 组件收缩与角色门控 ([a138f06](https://github.com/jjdufu/mazbri/commit/a138f0658c18bc70f4d206d00e07e4d002ecb13d))
* **ops:** step-13 Dashboard 并入产品 TopN；删除产品排行路由 ([4cac408](https://github.com/jjdufu/mazbri/commit/4cac4083e27574785ddabc56c484374b2ada8925))
* **ops:** step-14 Dashboard 并入近期异常；删除异常检测路由 ([909eebe](https://github.com/jjdufu/mazbri/commit/909eebe37658195085aa737ac522cec5cf88968a))
* **ops:** step-15 Dashboard 并入近 24h 变更；删除变更时间线路由 ([cfa6744](https://github.com/jjdufu/mazbri/commit/cfa674471175b179c11b331bd0e2888c6c84bfb9))
* **ops:** step-16 Dashboard 并入 SLO/证书徽章/底座红灯；删除 SLO 路由 ([49165f4](https://github.com/jjdufu/mazbri/commit/49165f4d2d2073413adeae157879d861e1ac24f8))
* **ops:** step-17 全库下钻/通知链统一到新 IA，清除兼容 redirect ([355b8f2](https://github.com/jjdufu/mazbri/commit/355b8f2ff8d052377e9c3fa1afbb9e6814e78194))
* **ops:** step-20 对齐 i18n/菜单文案并补齐大屏与总览互链 ([75c3c54](https://github.com/jjdufu/mazbri/commit/75c3c543da615d2dd0a2f4c20e43124c7040c782))
* **ops:** step-21 钉死 route_access 审计并统一 overview 瞬时时间窗 ([9a80440](https://github.com/jjdufu/mazbri/commit/9a80440d137bd5aa39214ba566273366482d9d3f))
* **ops:** 运维信息架构重构（侧栏收敛 / Tab 壳 / Dashboard 折叠） ([f227974](https://github.com/jjdufu/mazbri/commit/f227974038e091384e4d5a10304ad0ce687a3821))


### Bug Fixes

* **ci:** 补齐 Release 调用 ci.yml 的 actions/PR 读权限 ([3f8869b](https://github.com/jjdufu/mazbri/commit/3f8869bcc39d7e100383ea03c626d6d9705fec20))
* **ci:** 补齐 Release 调用 ci.yml 的 actions/PR 读权限 ([e8db9f6](https://github.com/jjdufu/mazbri/commit/e8db9f6da4320228e20848cc9a2e19ab7633958a))

## [0.2.14](https://github.com/jjdufu/mazbri/compare/v0.2.13...v0.2.14) (2026-11-02)


### Bug Fixes

* **web:** 静态公共路由跳过 validatePath，修复登录白屏 ([07874b5](https://github.com/jjdufu/mazbri/commit/07874b50c9b12ba47b205fd25f41190010ec68de))
* **web:** 静态公共路由跳过 validatePath，修复登录白屏 ([9f95aaa](https://github.com/jjdufu/mazbri/commit/9f95aaa4ca32aad237d7d14f5263096fd676c88c))

## [0.2.13](https://github.com/jjdufu/mazbri/compare/v0.2.12...v0.2.13) (2026-11-02)


### Features

* **mgmt:** 按角色收紧 stats/alerts 的 route_access ([4018f74](https://github.com/jjdufu/mazbri/commit/4018f746c453ee3e667d3a29a7033fe3b95b32a2))
* **ready:** 全服务上报 mazbri_rpc_ready 并与 /ready 同源 ([432c0a6](https://github.com/jjdufu/mazbri/commit/432c0a6ad2f40cad282a37a9c28354906dbcf68c))
* **web:** 侧栏运营优先并按角色裁剪运维菜单 ([c9b433e](https://github.com/jjdufu/mazbri/commit/c9b433e248656f752be337a078b9aa065e2c2e39))


### Bug Fixes

* **ci:** 补齐 traces 图表导入并拆分 admin 就绪检查 ([501c1d8](https://github.com/jjdufu/mazbri/commit/501c1d82169288ad319f9a1d8006ff0f076758b4))
* **mgmt-web:** 修复 OpsPage 首卡被纵向 flex 压扁截断 ([0c54f74](https://github.com/jjdufu/mazbri/commit/0c54f74016d321ffb03142bf5d22f1439924bc32))
* **mgmt-web:** 修复未登录 401 误报，并拆分运维监控与运营中心菜单 ([584eab9](https://github.com/jjdufu/mazbri/commit/584eab966deb35ff5e6740c7617a876cbd498cb3))
* **mgmt-web:** 修复运维页图表溢出与布局对齐 ([d0ad39a](https://github.com/jjdufu/mazbri/commit/d0ad39acc2cb47f76335e3c58017eb506cf43933))
* **mgmt-web:** 收尾运维页 Ops 壳与内联图表溢出 ([180ece5](https://github.com/jjdufu/mazbri/commit/180ece52fc9d9c41c436ba0361e59f32ef3c5dc5))
* **mgmt:** NotifyInput 反序列化强制要求 emails/webhooks 字段 ([b7e6825](https://github.com/jjdufu/mazbri/commit/b7e682520b8634a2c53b0427a15c4b2fe2aa2752))

## [0.2.12](https://github.com/jjdufu/mazbri/compare/v0.2.11...v0.2.12) (2026-11-01)


### Features

* **analytics:** 登记流控/缓存指标目录与配额、租户、响应缓存 OLAP 模板 ([7fd7d3e](https://github.com/jjdufu/mazbri/commit/7fd7d3e886299cc811e342c274b03e2c29d9f744))
* **mgmt:** 经营看板与对账日历 API，小时刷新收入成本物化视图 ([c86c5c7](https://github.com/jjdufu/mazbri/commit/c86c5c7962c26ceff6740b42f18145dd48b23c96))
* **ops:** 上线证书/License 页与变更时间线（步骤 22） ([0d4a3fb](https://github.com/jjdufu/mazbri/commit/0d4a3fb4211e68855a13f468123a6d14c6c98178))
* **ops:** 上线鉴权与安全事件页及 analytics 规则任务（步骤 25） ([5c2885f](https://github.com/jjdufu/mazbri/commit/5c2885f9f100eeaf38f2f5864df422cac79cce41))
* **ops:** 产品排行、容量预测与异常检测（步骤 26） ([1522cbc](https://github.com/jjdufu/mazbri/commit/1522cbc186f3bc16c2f50c649478cac3b2eff73d))
* **ops:** 埋点 gateway_quota_usage_ratio 并切换限流页与告警口径 ([de400c5](https://github.com/jjdufu/mazbri/commit/de400c5eeeebdfd5defd1727772926e5e26b36e3))
* **ops:** 步骤21 NOC 大屏与服务拓扑 ([f912536](https://github.com/jjdufu/mazbri/commit/f91253635b05c22e82ee2bcbc34463f709f5e5d6))
* **ops:** 步骤23 告警完善——静默/抑制/值班/通知渠道 ([5fc9e5b](https://github.com/jjdufu/mazbri/commit/5fc9e5b823d82f2085ac349847bc40d005327a4b))
* **ops:** 步骤24 SLO / 错误预算——定义、燃烧率与可靠性页 ([c72914e](https://github.com/jjdufu/mazbri/commit/c72914e7ab17e5614f70ab77a9251efe76da2b4d))
* **ops:** 运维控制台步骤 19–27 与后续修复正式合入 ([39c17d9](https://github.com/jjdufu/mazbri/commit/39c17d9ebfbd334e970300183e02847c8975bf5e))
* **ops:** 首页偏好与自定义看板（步骤 27） ([17ea75f](https://github.com/jjdufu/mazbri/commit/17ea75f08d1a04f3649a872ce205ac10c78ebfaa))
* **web:** 上线限流配额、缓存、对账中心、经营看板与租户 360 ([7416a58](https://github.com/jjdufu/mazbri/commit/7416a58f6de3ce59ed5496c8e8f6e0b1763ca412))
* 上线运维基础设施三页（管道/中间件/主机容器） ([689ca49](https://github.com/jjdufu/mazbri/commit/689ca49dc703594bedd75afc132fa694d8a80f4f))
* 登记运维基础设施指标目录与查询构造 ([967ca8a](https://github.com/jjdufu/mazbri/commit/967ca8a1df76c366f5663be0b5973039c5716f09))


### Bug Fixes

* **analytics:** CH 拓扑与时间过滤统一显式 UTC ([c23f270](https://github.com/jjdufu/mazbri/commit/c23f2700d83066df21c07dc0e3b0a647779759df))
* **analytics:** security_events OLAP 避免 formatDateTime 别名遮蔽 ts 列 ([a52a203](https://github.com/jjdufu/mazbri/commit/a52a203a0a3804c93d3f184edb1e4f2d4673f34c))
* **mgmt:** 为 pool_budget 文档中的 acquire_timeout 补反引号 ([0b3dcb2](https://github.com/jjdufu/mazbri/commit/0b3dcb28f904ff56971901c807b404ffa303ec36))
* **mgmt:** 修复 admin 登录 pool acquire 超时的根因 ([52ee7b9](https://github.com/jjdufu/mazbri/commit/52ee7b912279e379c69f17163341c115d9d28e93))
* **mgmt:** 登记运维可靠性与偏好 API 的路由访问控制 ([b28df83](https://github.com/jjdufu/mazbri/commit/b28df8387cb908cd31793b17da580874065459af))
* **ops:** 为 dev19-mock 注入限流 429 与响应缓存命中种子 ([7be3ece](https://github.com/jjdufu/mazbri/commit/7be3eced950fb5929fa9aee54389cea874463a04))
* **ops:** 修复基础设施页与调用拓扑的点测遗留问题 ([0caf729](https://github.com/jjdufu/mazbri/commit/0caf729325a31e28ac6ba88085c8f9395e4a6456))
* **web:** OLAP 响应经 unknown 再断言，消除 vue-tsc 类型重叠错误 ([0f0d7bf](https://github.com/jjdufu/mazbri/commit/0f0d7bf821b3b19c0436aa8410f494d047c29dba))
* **web:** 修复运维路由对象缺少闭合括号导致前端无法构建 ([4482d74](https://github.com/jjdufu/mazbri/commit/4482d7480474dfc9fc1c9be6f11a99089c9d02ee))

## [0.2.11](https://github.com/jjdufu/mazbri/compare/v0.2.10...v0.2.11) (2026-11-01)


### Features

* **alerting:** 邮件为默认告警通知渠道，评估轮次加 PG advisory lock（第 09 步跟进） ([b074355](https://github.com/jjdufu/mazbri/commit/b0743558c0695c76014114ec158ea82da9f86e15))
* **analytics,gateway,mgmt:** step 03 cost/stage columns and OLAP template API ([a907c01](https://github.com/jjdufu/mazbri/commit/a907c0104af00777f7cff579e1aabf7b74528701))
* **analytics:** 指标时序接口改为多序列返回，配合 Prometheus remote write 修复 P95/P99 ([1a8489b](https://github.com/jjdufu/mazbri/commit/1a8489b28fc34c8d62d3a1b7f5b10696db2a48d8))
* **metrics:** 11 个服务统一暴露 build_info、进程资源与 tokio 运行时指标（步骤 10） ([cc4ae48](https://github.com/jjdufu/mazbri/commit/cc4ae48f55650f464131e2ed172a506dab32e981))
* **metrics:** 采集 tarpc RPC 与依赖客户端 RED 指标（步骤 11） ([4e60d0a](https://github.com/jjdufu/mazbri/commit/4e60d0abce789967a67edd1db744c5bb081dfa58))
* **ops:** gateway RED, latency breakdown and error analysis pages (step 06) ([c274be2](https://github.com/jjdufu/mazbri/commit/c274be2ef7d4644ef9db5a7ba9f3cb8b15b2a72a))
* **ops:** global overview, service health matrix and detail (step 05) ([59699a5](https://github.com/jjdufu/mazbri/commit/59699a592cc8c432c5a1d6ab8e6fa79cff0d1898))
* **ops:** supplier SLA, breaker/retry and billing pipeline health pages (step 07) ([7f19884](https://github.com/jjdufu/mazbri/commit/7f198841d9e485c55da7d9a3a5671cbbfd48d27c))
* **ops:** 最小告警中心（第 09 步）——规则评估、事件生命周期、webhook 通知与管理台页面 ([42e639e](https://github.com/jjdufu/mazbri/commit/42e639e407ebbc64ed34785022d10b05d7d2d4b5))
* **ops:** 步骤 08 调用检索页（合并客户/上游调用监控，直方图 + 阶段 Tab） ([32a486d](https://github.com/jjdufu/mazbri/commit/32a486d95e28f19d3551396482115b5880226195))
* **ops:** 步骤 12 采集与业务埋点 ([c862a80](https://github.com/jjdufu/mazbri/commit/c862a8063c6fb007e4e3d6926943f68cf44d0dea))
* **otlp:** 全量采集、span 白名单、SpanLimits 与可观测的导出队列（步骤 17） ([939eb2c](https://github.com/jjdufu/mazbri/commit/939eb2c3f6f9bba6b382000d5cb3bf6238799c90))
* **ratelimit:** api_limits 只保留 {qps,burst} 对象格式 ([9652b88](https://github.com/jjdufu/mazbri/commit/9652b883c8764531e781564001ab10f82d4ab411))
* **trace:** W3C Trace Context 跨 HTTP / gRPC / tarpc 透传 ([677bbb4](https://github.com/jjdufu/mazbri/commit/677bbb40173de6f278d11dd7f415296fbc40bc09))
* **trace:** 关键路径 span 埋点与日志 trace_id/span_id 关联 ([2efb066](https://github.com/jjdufu/mazbri/commit/2efb066021e448023d1cc78f71b17fc0cd482381))
* **trace:** 控制台 Trace 检索、瀑布详情、服务依赖与各页跳转（步骤 18） ([6501414](https://github.com/jjdufu/mazbri/commit/650141471ff75b7e3e163f83f600b549c0ee70c3))
* **web:** role-based home, ops overview/screen shell, shared ops widgets (step 04) ([a180bc4](https://github.com/jjdufu/mazbri/commit/a180bc49a2a6c0bbd45ac4a759bda4d94d678abd))


### Bug Fixes

* **analytics:** reject non-unix-second timestamp filters with 400 ([15b0d26](https://github.com/jjdufu/mazbri/commit/15b0d2643860a0ba094c6105a2925f0b3cbd46bb))
* **gateway:** cbpro 预热改用 CBProServiceClient，移除误用的 HttpUpstream tarpc 池 ([cd86c3e](https://github.com/jjdufu/mazbri/commit/cd86c3e57d49a129065b57bd5f4218e69a9259da))
* **metrics:** 修正监控指标口径并按 event_target 过滤访问日志（步骤 02） ([7d2206b](https://github.com/jjdufu/mazbri/commit/7d2206b3a1f60ffa3c21b7dc9466b9800268f3ac))
* **metrics:** 未接入数据库的服务健康状态不再判为不健康 ([5c503ea](https://github.com/jjdufu/mazbri/commit/5c503eac3ddfd2fa58e31bedf989ae59912aa2db))
* **ops:** call-search trace links, time picker, histogram brush, deep-link aliases, unix input zone ([92b849b](https://github.com/jjdufu/mazbri/commit/92b849b094eb253bd8b95f452fc711a89af7ed17))
* **ops:** 调用检索参数、trace 计费流水数据源与总览 P99 曲线点击（步骤 18 补修） ([acf143a](https://github.com/jjdufu/mazbri/commit/acf143aae89d559b5c54eab80216b84271a48f1b))
* **otel:** export spans via Vector OTLP receiver (step 14) ([6408e20](https://github.com/jjdufu/mazbri/commit/6408e20ab70fca0ee2de53a77347991f218d4c1b))
* **step18c:** unix-second time filters; log gateway rejections to request_logs ([ddb5eee](https://github.com/jjdufu/mazbri/commit/ddb5eeef773727f0f809f821ed350c0a497cdde6))

## [0.2.10](https://github.com/jjdufu/mazbri/compare/v0.2.9...v0.2.10) (2026-10-29)


### Features

* **mfa:** 前端按六类提权拦截，并去掉顶栏倒计时 ([87a0b39](https://github.com/jjdufu/mazbri/commit/87a0b39dbd2eb96d42028c4d3e605355e5bd6290))
* **mfa:** 增加六类独立提权窗口的类型和 Redis 键 ([de90202](https://github.com/jjdufu/mazbri/commit/de902022d09e25e32452d7aa76359e7a2f3d230b))
* **mfa:** 把提权文案和审计展示改成六类各自计时 ([395d2ae](https://github.com/jjdufu/mazbri/commit/395d2ae16712493ce0b093d4717dabd80ea2ac2b))
* **mfa:** 敏感操作改为六类独立的 15 分钟窗口 ([99ac3ad](https://github.com/jjdufu/mazbri/commit/99ac3ad440f7744f66fd0cf1759140a475c5fb91))


### Bug Fixes

* **mfa:** 修六类提权验证里发现的缺口 ([9e835dd](https://github.com/jjdufu/mazbri/commit/9e835dda28a4205be431bb9546b7ac3dfeba82e2))
* **mfa:** 去掉已删除的全局 MFA 策略列依赖 ([c86a1e6](https://github.com/jjdufu/mazbri/commit/c86a1e6b14d883b958e57c394bed1f7e0765acc3))
* **mfa:** 绑定成功只启用开关，不再打开提权窗口 ([cfeabe2](https://github.com/jjdufu/mazbri/commit/cfeabe2fa92ff6323ef5f16e40dfa3a4b5af4edc))
* **mfa:** 补上 MfaStepUpDialog 的全局组件类型登记 ([7603731](https://github.com/jjdufu/mazbri/commit/7603731166a0bb7bd1d55d79378271b69690fa6e))

## [0.2.9](https://github.com/jjdufu/mazbri/compare/v0.2.8...v0.2.9) (2026-10-28)


### Bug Fixes

* **auth:** 阶段令牌写库失败可回滚，并隔离登录 401 ([89479db](https://github.com/jjdufu/mazbri/commit/89479dbb02c7623ab66396df06ae6c709e114766))
* **auth:** 阶段令牌写库失败可回滚，并隔离登录 401 ([43d47f2](https://github.com/jjdufu/mazbri/commit/43d47f2f32bc6536e21db22fd4d1e2603625f0b6))

## [0.2.8](https://github.com/jjdufu/mazbri/compare/v0.2.7...v0.2.8) (2026-10-28)


### Features

* **mfa:** 为提权窗口增加 bootstrap 时长并收紧锁定配置 ([4617b89](https://github.com/jjdufu/mazbri/commit/4617b89ac446a373081c5bf84f4298d6e3275851))
* **mfa:** 用会话提权窗口替换逐请求验证码 ([a4196d7](https://github.com/jjdufu/mazbri/commit/a4196d75e56ebd357b94cc510fbca6da6deb59d4))
* **mfa:** 用会话提权窗口替换逐请求验证码 ([4dea3d1](https://github.com/jjdufu/mazbri/commit/4dea3d143da9d2520e9bb48b928250b14856ef74))


### Bug Fixes

* **mfa:** 提权失败回滚窗口，启用关闭重签会话并补齐错误体 ([d4e7ac9](https://github.com/jjdufu/mazbri/commit/d4e7ac92c2537ca7d0a1c6a305af8e2ce0310b62))

## [0.2.7](https://github.com/jjdufu/mazbri/compare/v0.2.6...v0.2.7) (2026-10-27)


### Features

* **cert:** scoped service tokens, actor claims v2 (HMAC) and keyless recovery ([#20](https://github.com/jjdufu/mazbri/issues/20)) ([c000afa](https://github.com/jjdufu/mazbri/commit/c000afa9d92e9869ec1e9fa9c28234cd28a1bc9e))

## [0.2.6](https://github.com/jjdufu/mazbri/compare/v0.2.5...v0.2.6) (2026-10-26)


### Features

* **mgmt:** audit middleware, role model, MFA per-feature + unified cross-service audit ([#18](https://github.com/jjdufu/mazbri/issues/18)) ([99cee99](https://github.com/jjdufu/mazbri/commit/99cee9906ea3355c16c5258e6621f5d68ca88113))

## [0.2.5](https://github.com/jjdufu/mazbri/compare/v0.2.4...v0.2.5) (2026-10-26)


### Features

* **web:** flat sidebar, denser layout and live appearance preview ([#16](https://github.com/jjdufu/mazbri/issues/16)) ([98c0776](https://github.com/jjdufu/mazbri/commit/98c077688af361a0ea1be5984a0f8f0bb0c25658))

## [0.2.4](https://github.com/jjdufu/mazbri/compare/v0.2.3...v0.2.4) (2026-10-25)


### Features

* **ssrf:** add [ssrf].allow_private_network switch for bypass and mgmt ([#14](https://github.com/jjdufu/mazbri/issues/14)) ([88be850](https://github.com/jjdufu/mazbri/commit/88be85081f8ff950e6eae43772e77abef3ce28be))

## [0.2.3](https://github.com/jjdufu/mazbri/compare/v0.2.2...v0.2.3) (2026-10-24)


### Bug Fixes

* mTLS certs only for mTLS services; gateway /health decoupled from downstreams; probe 503 not logged as ERROR ([#11](https://github.com/jjdufu/mazbri/issues/11)) ([5e82d55](https://github.com/jjdufu/mazbri/commit/5e82d55adc2b59a076a5aa9c144289eb81b221bd))

## [0.2.2](https://github.com/jjdufu/mazbri/compare/v0.2.1...v0.2.2) (2026-10-24)


### Bug Fixes

* **analytics:** compute stats from request_logs FINAL, drop pre-aggregated MV reads ([#9](https://github.com/jjdufu/mazbri/issues/9)) ([ba2671f](https://github.com/jjdufu/mazbri/commit/ba2671f85f11dbbb0a5a8906ee6296a7ae40594f))

## [0.2.1](https://github.com/jjdufu/mazbri/compare/v0.2.0...v0.2.1) (2026-10-24)


### Features

* billing batch charge + gateway charge retry, L1/L3 reconciliation, perf fixes, ClickHouse log dedup ([#7](https://github.com/jjdufu/mazbri/issues/7)) ([1b88aa7](https://github.com/jjdufu/mazbri/commit/1b88aa7120a04d90a5b3b190f8610c9dba6dc4a6))

## [0.2.0](https://github.com/jjdufu/mazbri/compare/v0.1.0...v0.2.0) (2026-10-23)


### ⚠ BREAKING CHANGES

* remove Fury/payload codec (JSON only); delete execute/transform, billing_type, tenant status enum (→ enabled), BinaryEncoding; required egress fields and api:* scopes; strict supplier parsing; audit q-only + fixed export; reconciliation gateway-only; idempotency fail-closed on Redis error (503); deny_unknown_fields on owned inputs; pedantic lints clean with no allows.

### Features

* remove Fury codec and legacy compat layers ([#5](https://github.com/jjdufu/mazbri/issues/5)) ([2e25409](https://github.com/jjdufu/mazbri/commit/2e254099db8cbb3755b425bcc2ad253efc5535ae))

## [0.1.0](https://github.com/jjdufu/mazbri/compare/v0.0.1...v0.1.0) (2026-10-22)


### ⚠ BREAKING CHANGES

* service names are now prefixed (mgmt -> mazbri-mgmt, incl. HKDF context; admin DB must be rebuilt); RUNTIME_ENV, bootstrap port/ip, registration.port, presets, DatabaseConfig.url, unused tls fields and cbpro-ext `[clients.gateway]` are removed; every service requires `[cert_service] url` and configs reject unknown fields.

### Features

* unified service identity, single bootstrap parse, workspace pedantic lints ([#3](https://github.com/jjdufu/mazbri/issues/3)) ([31a19cb](https://github.com/jjdufu/mazbri/commit/31a19cb10db636f02a2f19375033cb9dc08c99c8))

## 0.0.1 (2026-10-20)


### Bug Fixes

* switch to path deps, clean strict clippy warnings, fix frontend type errors ([aed2808](https://github.com/jjdufu/mazbri/commit/aed28089ca430f33a545cf077ebc76ed558b1a96))
