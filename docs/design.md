# contrib-scout 设计（0.3，第一性原则重写）

## 要解决的问题只有一个

多个 agent 在同一台机器上找开源贡献机会：搜索仓库 → 读贡献/AI 政策 → 拉 issue 列表 → 读具体 issue。
没有共享状态时，每个 agent 都会重复请求同一份数据、重复阅读同一个仓库的政策、重复分析早已被接手或被拒绝的 issue。

所以 contrib-scout 只做两件事：

1. **共享缓存 + 单飞**：同一个读请求在缓存有效期内只发一次；两个进程同时要同一份数据时，一个去拿，另一个等它的结果。
2. **共享标记**：agent 读完之后留下结论（状态 + 一句话说明 + 自由标签），之后所有读取都把这些标记附在结果上。

它不做决定，不设门禁，不写 GitHub。标记是 agent 之间自由共享的信息，不是规则。

定位是共享小抄加协作中心：帮 agent 快速起步，不让每个 agent 重复获取同样的信息。软件手段不如 agent 临场判断，所以工具只辅助、不限制：给准确的数据和提示，并且说清楚自己没看到什么（没读的文件、被截断的列表、只拿到一部分的结果），判断留给 agent。

## 数据模型

一个 SQLite 文件（默认是用户数据目录下的 `state.db`：macOS 为 `~/Library/Application Support/contrib-scout/state.db`，Linux 为 `~/.local/share/contrib-scout/state.db`，Windows 在 `contrib-scout\data\` 下），两张表：

- `cache(key, value, fetched_at)`：规范化后的 JSON 结果。key 形如 `issues:owner/repo`、`policy:owner/repo:<--path 列表>`、`issue:owner/repo#12`、`search:repos:30::<query>`。只有完整的结果才写入：GraphQL 在数据旁边返回 `errors`、搜索结果形状不对，都算失败，不缓存。
- `marks(repo, number, status, note, tags, agent, marked_at, seen_at)`：`number = 0` 表示仓库本身。每个目标一行。`seen_at` 是打标记时 agent 所依据的那份缓存数据的获取时间。

0.2 及更早版本的数据库（默认文件名 `contrib-scout.db`）布局不同，不读取也不迁移；把 `--db` 指向这样的文件会得到明确的报错。库的 `user_version` 为 10；版本一致时打开数据库不执行任何写语句，读命令因此不会排在写命令后面。

单飞：`<db>.locks/<fnv(key)>.lock` 文件锁。拿锁后再查一次缓存，命中就直接返回。

认领：`mark --status wip` 在一个 `BEGIN IMMEDIATE` 事务里“检查 + 写入”，并且从不覆盖已有的标记：其他 agent 的标记在 `held_by_others` 里返回；自己已有的最终结论原样保留，在 `already_marked_by_you` 里返回（否则“先认领再读”会把自己的结论连同备注一起抹掉）。`wip` 15 分钟后过期（防止 agent 崩溃后目标永久卡住）：过期的认领在所有输出里带 `expired: true`、视为未标记，可被原子接管，输出 `took_over_expired`。最终标记可以覆盖别人的标记（信息可以更新），输出在 `replaced` 里列出被覆盖的内容。`unmark` 在 `removed` 里列出删掉的标记，但不删别人仍有效的认领（过期后被接管的 agent 清理自己的 `wip` 时，不应删掉接管者的），而是放进 `held_by_others`。

agent 之间只靠名字区分：打标记必须有非空的名字，同时运行的每个 agent 要用各自的名字。

issue 列表里的 `last_human_comment` / `maintainer_replied` 忽略 bot 评论（自动分析、CI 报告），因为有些仓库每个 issue 都有 bot 的长评论，评论数因此失真。bot 的判断是：GitHub 的 Bot 类型、以 `[bot]` 结尾，或登录名以 `bot` / `robot` 结尾、含有 `-bot-`（`k8s-triage-robot`、`llvmbot` 这类账号是普通用户类型，其中有的还是组织成员）。列表看最近 10 条评论，`issue` 看取回的整串评论（最多 100 条）。`linked_prs` 的每一条带 `repo`：fork 或别的仓库里的同号 PR 不是本仓库的修复。

`issue` 用一次 GraphQL 查询获取合并后会关闭该 issue 的开放 PR（`linked_prs`），同时读取包含历史 PR 的前 100 条关联和最近 100 条交叉引用事件。若仍有未展示的关联或更早的事件，`pr_references_truncated` 为 true。按 PR 的完整 URL 忽略大小写去重，优先采用 GitHub 的明确关联。

时间线事件会在 PR 修改后保留。对其余 PR，检查 GitHub 渲染的当前正文和标题中是否有指向该 issue 的链接（`evidence` 为 `body` 或 `title`）。这样由 GitHub 解析短号和跨仓库引用，不靠标题词义猜测。开放提及放入 `mentioned_in_prs`。已关闭未合并与已合并的明确关联或提及分别放入 `closed_unmerged_prs` 和 `merged_prs`。仅有时间线证据的 PR 在 `cross_referenced_prs` 中保留状态、事件链接和触发者，可能来自评论、机器人或先前的版本。提及本身不足以认定有人接手。旧版详情缓存缺少新字段时按原键加锁重取一次。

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

新标签不拦截：`mark` 照常写入从未出现过的标签；只有当已有标签看起来是同一个意思时（同命名空间，并且有相同或前 5 个字符相同的词，`required`、`needs`、`no` 这类泛词不算），才在输出的 `new_tags` 里列出来作为提示。没有相似标签就没有提示。

“变更”规则只有一条：GitHub 上 issue 的 `updated_at` 晚于标记所依据的那份数据（`seen_at`；没有时退回标记时间），就视为标记过时，issue 回到 `changed_since_marked` 里重新给人看。用 `seen_at` 而不是标记时间，是因为 agent 判断时看的可能是最多 30 分钟前的缓存，缓存之后、标记之前的更新否则永远不会被提示。只认仍在有效期内的缓存行（issue 10 分钟、列表 30 分钟）：过期的行已经不会再被读到，不能代表标记者看到的内容，这时用标记时间。issue 自己的缓存和所在仓库的列表缓存都在有效期内时取较旧的一份：工具不知道标记者读的是哪一份，取旧的最多让一次更新被多提示一遍，取新的则可能把标记者没看到的更新藏起来。从搜索结果直接打的标记也用标记时间。仓库标记不会因为有新 push 而失效。

## 命令

| 命令 | 请求 |
|---|---|
| `search repos|issues <query>` | 1 次 REST 搜索，最多 100 条（缓存 6h）；GitHub 只返回部分结果时带 `incomplete` |
| `policy owner/repo [--path f] [--text]` | 2 次 GraphQL（仓库里有要看的子目录时 3 次）：平铺列出根目录、`.github/`、`docs/`、`doc/`、`Documentation/`（含 `owner/.github`），只对 PR 模板、contributing、AI、process 这类子目录再列一层（把所有子目录一次展开会在大仓库上撞到 GitHub 的超时），再读文件名像贡献或 AI 政策的文件（按文件名分词匹配，最多 12 个；`docs/` 这类目录里 AI 字样要和 policy / guidelines / usage 之类的词一起出现才算，否则 AI 项目的产品文档会挤掉真正的贡献文件）、PR 模板目录、README 里所有标题与贡献或 AI 规则有关的小节（文档标题和一级标题里的 AI 字样不算，否则 AI 项目的整篇 README 都会被当成规则）和 `--path` 指定的文件；输出文件里的链接（仓库内的解析成可直接传给 `--path` 的路径）。`--path` 只返回所要的文件（否则每次都重复整份 policy）。GitHub 自己的事实也带上：仓库描述、`pull_requests`（`disabled` / `collaborators_only` / `enabled`）、`issues_enabled`（镜像仓库的决定性信息往往只在这里）。没读的也列出来：`not_read`（匹配但超出数量的文件）、`other_docs`（行为准则、安全、治理等文档）、`readme_headings`（README 的全部标题）；符号链接标 `symlink_to`，内容相同的副本标 `same_as`，fork 和改名标 `fork_of` / `moved_to`（缓存 24h） |
| `issues owner/repo [--limit n]` | 每 100 个开放 issue 1 次 GraphQL，最多 1000 个（缓存 30min）；带关联 PR、指派人、标签、正文摘要、作者身份；默认完整输出 20 个未标记的。超过 1000 个时 `capped: true`，保留最近更新的；`issues_enabled: false` 表示仓库关闭了 issue |
| `issue owner/repo#n` | 1 次 GraphQL：正文、最近 100 条评论、关联 PR、开放提及、历史 PR 和弱交叉引用（缓存 10min） |
| `mark` / `unmark` / `marks` / `tags` | 0 |

## 刻意不做的

v0.2 的门禁（gate start / gate pr）、本地 claim 租约、配额预留与共享暂停、策略复核提醒、gate 审计日志、sync/track 索引、doctor、config 文件。
它们都在回答“要不要允许 agent 做某事”，而这个工具要回答的只是“别人已经知道了什么”。需要时 agent 自己用 `gh` 做实时检查即可。

缓存窗口（issue 列表最多 30 分钟）有意保留：不为消除它增加请求，需要最新数据时用 `--refresh`。

`mark` 不校验目标是否存在，也不拒绝 PR 链接（`search issues` 的结果里本来就有 PR）；除 `skip` 必须带备注（否则后来者无从知道为什么跳过）外，备注不强制。这些都交给 agent 自己判断。不为极端工况加固：超大编号、只读数据库文件、上百 KB 的备注、读操作不是快照等。
