# contrib-scout 设计（dev 分支，第一性原则重写）

## 要解决的问题只有一个

多个 agent 在同一台机器上找开源贡献机会：搜索仓库 → 读贡献/AI 政策 → 拉 issue 列表 → 读具体 issue。
没有共享状态时，每个 agent 都会重复请求同一份数据、重复阅读同一个仓库的政策、重复分析早已被接手或被拒绝的 issue。

所以 contrib-scout 只做两件事：

1. **共享缓存 + 单飞**：同一个读请求在缓存有效期内只发一次；两个进程同时要同一份数据时，一个去拿，另一个等它的结果。
2. **共享标记**：agent 读完之后留下结论（状态 + 一句话说明 + 自由标签），之后所有读取都把这些标记附在结果上。

它不做决定，不设门禁，不写 GitHub。标记是 agent 之间自由共享的信息，不是规则。

## 数据模型

一个 SQLite 文件（默认在用户数据目录 `contrib-scout/data/state.db`），两张表：

- `cache(key, value, fetched_at)`：规范化后的 JSON 结果。key 形如 `issues:owner/repo`、`policy:owner/repo`、`issue:owner/repo#12`、`search:repos:30::<query>`。
- `marks(repo, number, status, note, tags, agent, marked_at)`：`number = 0` 表示仓库本身。每个目标一行，后写覆盖前写。

单飞：`<db>.locks/<fnv(key)>.lock` 文件锁。拿锁后再查一次缓存，命中就直接返回。

认领：`mark --status wip` 在一个 `BEGIN IMMEDIATE` 事务里“检查 + 写入”，已被其他 agent 标记的目标不会被覆盖，而是在 `held_by_others` 里返回对方的标记。`wip` 15 分钟后过期（防止 agent 崩溃后目标永久卡住）：过期的认领可被原子接管，输出 `took_over_expired`；列表里过期的 `wip` 视为未标记。最终标记可以覆盖别人的标记（信息可以更新），但输出会在 `replaced` 里列出被覆盖的内容。

issue 列表里的 `last_human_comment` / `maintainer_replied` 忽略 bot 评论（自动分析、CI 报告），因为有些仓库每个 issue 都有 bot 的长评论，评论数因此失真。

## 标记

| status | 含义 | 之后的列表里隐藏？ |
|---|---|---|
| `skip` | 不值得看（不收外部 PR、禁 AI PR、issue 已被接手/已被拒绝……） | 是 |
| `shortlist` | 推荐 | 否 |
| `info` | 只记录事实，不下结论（例：允许 AI 但要求人类审查并负责） | 否 |
| `wip` | 有 agent 正在读 | 是 |

精确度来自 note 和 tags，而不是更多的状态。推荐标签（可自由扩展）：

- 仓库：`pr:not-accepted`、`pr:issue-first`、`pr:cla-required`、`ai:banned`、`ai:autonomous-banned`、`ai:disclose`、`ai:human-review-required`、`ai:allowed`、`ai:no-policy`、`repo:archived`
- issue：`issue:assigned`、`issue:has-pr`、`issue:rejected`、`issue:needs-info`、`issue:needs-maintainer-decision`、`issue:needs-game-verification`（或其他“需要特定环境才能验证”）、`issue:too-large`、`issue:third-party`、`issue:maintainer-recommended`、`issue:docs`、`issue:verifiable-offline`

新标签不拦截：`mark` 照常写入从未出现过的标签，只在输出的 `new_tags` 里列出同命名空间、共享词的已有标签作为提示。

“变更”规则只有一条：GitHub 上 issue 的 `updated_at` 晚于标记时间，就视为标记过时，issue 回到 `changed_since_marked` 里重新给人看。仓库标记不会因为有新 push 而失效。

## 命令

| 命令 | 请求 |
|---|---|
| `search repos|issues <query>` | 1 次 REST 搜索（缓存 6h） |
| `policy owner/repo [--path f] [--text]` | 2 次 GraphQL：列出根目录、`.github/`、`docs/`（含 `owner/.github`），再读匹配的文件、README 的 Contributing 小节和 `--path` 指定的文件；输出文件中出现的链接（缓存 24h） |
| `issues owner/repo` | 每 100 个开放 issue 1 次 GraphQL，最多 1000 个（缓存 30min）；带关联 PR、指派人、标签、正文摘要 |
| `issue owner/repo#n` | 1 次 GraphQL：正文、最近 100 条评论、关联 PR（缓存 10min） |
| `mark` / `unmark` / `marks` / `tags` | 0 |

## 刻意不做的

v0.2 的门禁（gate start / gate pr）、本地 claim 租约、配额预留与共享暂停、策略复核提醒、gate 审计日志、sync/track 索引、doctor、config 文件。
它们都在回答“要不要允许 agent 做某事”，而这个工具要回答的只是“别人已经知道了什么”。需要时 agent 自己用 `gh` 做实时检查即可。

缓存窗口（issue 列表最多 30 分钟）有意保留：不为消除它增加请求，需要最新数据时用 `--refresh`。
