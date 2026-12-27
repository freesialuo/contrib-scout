# contrib-scout 设计（0.3，第一性原则重写）

## 要解决的问题只有一个

多个 agent 在同一台机器上找开源贡献机会：搜索仓库 → 读贡献/AI 政策 → 拉 issue 列表 → 读具体 issue。
没有共享状态时，每个 agent 都会重复请求同一份数据、重复阅读同一个仓库的政策、重复分析早已被接手或被拒绝的 issue。

所以 contrib-scout 只做两件事：

1. **共享缓存 + 单飞**：同一个读请求在缓存有效期内只发一次；两个进程同时要同一份数据时，一个去拿，另一个等它的结果。
2. **共享标记**：agent 读完之后留下结论（状态 + 一句话说明 + 自由标签），之后所有读取都把这些标记附在结果上。

它不做决定，不设门禁，不写 GitHub。标记是 agent 之间自由共享的信息，不是规则。

## 定位和边界

agent 本来就能用 `gh` 查到这些信息。contrib-scout 的用处是让多个 agent 少发重复的请求，少做重复的判断。

- **缓存是主体。** 缓存 issue、仓库信息和搜索结果。一次阅读需要的内容用 GraphQL 合并成尽量少的请求，只有搜索走 REST。
- **标记由 agent 自己写。** 标什么、用什么标签都由 agent 决定。工具不预先给仓库下“接受 AI”或“禁止 AI”这类结论，只在已有相近标签时提示一声，方便复用和筛选。
- **`policy` 是附带的。** 项目的规矩应该由 agent 自己去读。工具只是顺手缓存人类贡献者会看的那几类文件（CONTRIBUTING、README 的相关小节、PR 模板、AI 政策），返回原文，不解读。
- **只覆盖常见情况。** 很少有项目会故意把规矩写得难找。遇到少见的写法，agent 自己多查一次就行，不为它增加代码。
- **行为和描述一致。** 宁可报错，也不给看似正确的错误答案。没读的文件、被截断的列表、只拿到一部分的结果，都要说出来。agent 看到错误会重试或直接用 `gh`，看到错误的答案却很难发现。

取舍按这个顺序：会误导 agent 的先修，能减少常见请求的其次，只给少见输入添便利的不做。接下来的安排见 [roadmap.md](roadmap.md)。

## 数据模型

一个 SQLite 文件（默认是用户数据目录下的 `state.db`：macOS 为 `~/Library/Application Support/contrib-scout/state.db`，Linux 为 `~/.local/share/contrib-scout/state.db`，Windows 在 `contrib-scout\data\` 下），两张数据表：

- `cache(key, value, fetched_at)`：规范化后的 JSON 结果。key 形如 `issues:owner/repo`、`policy:owner/repo:<--path 列表>`、`issue:owner/repo#12`、`search:repos:30::<query>`。只有完整的结果才写入：GraphQL 在数据旁边返回 `errors`、搜索结果形状不对，都算失败，不缓存。
- `marks(repo, number, status, note, tags, agent, marked_at, seen_at)`：`number = 0` 表示仓库本身。每个目标一行。`seen_at` 是打标记时 agent 所依据的那份缓存数据的获取时间。

0.2 及更早版本的数据库（默认文件名 `contrib-scout.db`）布局不同，不读取也不迁移；把 `--db` 指向这样的文件会得到明确的报错。库的 `user_version` 为 10；版本一致时打开数据库不执行任何写语句，读命令因此不会排在写命令后面。

首次写入缓存时，工具创建一张只有一行的 `cache_maintenance` 表，记录清理时间，同时清理获取时间早于七天前的缓存行。此后，距上次清理满 24 小时的第一次缓存写入会再次清理，包括刷新已有键。清理和时间记录在同一个写事务中提交，所有进程共用这份记录。SQLite 会复用释放的页。最长的读取有效期为一天，标记仍单独保存在 `marks` 表中。

单飞：`<db>.locks/<fnv(key)>.lock` 文件锁。拿锁后再查一次缓存，命中就直接返回。进程可能已经打开一个锁文件、正在等锁或即将加锁，在线删除会让同一个键出现两把锁。锁目录只能在所有使用这个数据库的进程都已退出、且清理期间没有新进程启动时删除。

认领：`mark --status wip` 在一个 `BEGIN IMMEDIATE` 事务里“检查 + 写入”，并且从不覆盖已有的标记：其他 agent 的标记在 `held_by_others` 里返回；自己已有的最终结论原样保留，在 `already_marked_by_you` 里返回（否则“先认领再读”会把自己的结论连同备注一起抹掉）。`wip` 15 分钟后过期（防止 agent 崩溃后目标永久卡住）：过期的认领在所有输出里带 `expired: true`、视为未标记，可被原子接管，输出 `took_over_expired`。最终标记可以覆盖别人的标记（信息可以更新），输出在 `replaced` 里列出被覆盖的内容。`unmark` 在 `removed` 里列出删掉的标记，但不删别人仍有效的认领（过期后被接管的 agent 清理自己的 `wip` 时，不应删掉接管者的），而是放进 `held_by_others`。

agent 之间只靠名字区分：打标记必须有非空的名字，同时运行的每个 agent 要用各自的名字。

issue 列表里的 `last_human_comment` / `maintainer_replied` 忽略 bot 评论（自动分析、CI 报告），因为有些仓库每个 issue 都有 bot 的长评论，评论数因此失真。bot 的判断是：GitHub 的 Bot 类型、以 `[bot]` 结尾，或登录名以 `bot` / `robot` 结尾、含有 `-bot-`（`k8s-triage-robot`、`llvmbot` 这类账号是普通用户类型，其中有的还是组织成员）。列表看最近 10 条评论，`issue` 看取回的整串评论（最多 100 条）。`linked_prs` 的每一条带 `repo`：fork 或别的仓库里的同号 PR 不是本仓库的修复。

`issue` 用一次 GraphQL 查询获取合并后会关闭该 issue 的开放 PR（`linked_prs`），同时读取包含历史 PR 的前 100 条关联和最近 100 条交叉引用事件。若仍有未展示的关联或更早的事件，`pr_references_truncated` 为 true。按 PR 的完整 URL 忽略大小写去重，优先采用 GitHub 的明确关联。

时间线事件会在 PR 修改后保留。对其余 PR，检查 GitHub 渲染的当前正文和标题中是否有指向该 issue 的链接（`evidence` 为 `body` 或 `title`）。这样由 GitHub 解析短号和跨仓库引用，不靠标题词义猜测。开放提及放入 `mentioned_in_prs`。已关闭未合并与已合并的明确关联或提及分别放入 `closed_unmerged_prs` 和 `merged_prs`。仅有时间线证据的 PR 在 `cross_referenced_prs` 中保留状态、事件链接和触发者，可能来自评论、机器人或先前的版本。提及本身不足以认定有人接手。旧版详情缓存缺少新字段时按原键加锁重取一次。

## 可追溯的补充信息

基础列表与详情仍使用原来的键、有效期和单飞锁。先分组、应用用户的 `--limit`，再为输出行补充计数。详情同样只在输出副本上附加证据。补充查询各自按键单飞，`partial: false` 的结果会写入缓存，即使达到采样上限，也保留原有的 `truncated` 和覆盖范围。GraphQL 错误、缺失字段、状态冲突或无法确定的关闭区间会使结果无法缓存，刷新时仍保留先前的有效副本。旧缓存没有 `partial` 字段时，沿用 `complete: true` 且 `truncated: false` 的条件。基础 `meta` 只描述基础读取。补充查询不参与 `seen_at`、排序、过滤、认领或打标记。旧版详情缓存如果缺少评论链接，原评论仍可读，意见覆盖标成不完整，刷新或到期后再取链接。新取回的评论缺少必要的身份、时间、正文或链接时，标记 `comment_evidence_incomplete`，仍返回本次详情但不替换缓存。

- **历史 PR**。按 `closed_unmerged_prs`、`merged_prs` 的原顺序最多查 5 个，跨 issue 复用 `pr-history:owner/repo#n`（10 分钟）。每个 PR 取最近 50 条已提交审查、100 条讨论、20 个审查线程各最近 10 条行内评论、10 次关闭或重开事件。保留原文、链接、时间、作者、GitHub 身份和机器人标记。关闭事件只有操作人，不推测其身份。超限、读取失败和目标缺失分别标 `history.unavailable` 为 `limit`、`read_failed` 和 `missing_target`，状态与基础快照不一致时标 `state_changed`。
- **关闭缘由**。`history.closure.status` 的 `stated` 只采信最后关闭者本人在最近一次重开之后（未重开则从头算）明确说明原因的部分中英文句式。沿 `evidence_urls` 查看原文。只有其他人工讨论时标 `discussion_only`，没有可用说明时标 `unknown`。实机验证不足、要求修改、关闭未合并均不能单独证明需求遭到否定。
- **意见**。`maintainer_opinions.entries` 收录 issue 评论和同仓库历史 PR 中带来源的维护者发言，使用 OWNER、MEMBER、COLLABORATOR 排除机器人后作为身份依据。保留不同人及同一人先后的原话。仅对少量直接表态的中英文开头标 `support` 或 `opposition`，其他保留为 `discussion`。区分 `request`、`implementation`、`unknown`。PR 中的批准只支持该实现，要求修改本身只表示讨论。一个 PR 可以涉及多个 issue，不能把 PR 里的泛称归给某一个需求。不汇总成结论。
- **近期活动**。`maintainers:owner/repo`（30 分钟）取最近更新的 30 个 PR，各看最近 10 条审查和前 20 个文件。按创建或提交时间筛选 `since` 到 `until` 的 30 天，`coverage` 列出看不到和截断的部分。如果第 30 个 PR 的最后更新时间早于 `since`，后续 PR 也都在观察期之前。活动中的 `inferred_paths` 只表示相关 PR 涉及的路径。按 `.github/CODEOWNERS`、根目录、`docs/` 次序保留首份文件原文（最多 20,000 字符）及链接，不推断团队成员、规则有效性或某人负责的模块。
- **列表计数**。按未标记、变更、已标记的输出顺序取前 100 条，每批最多 25 条，按仓库和批内排序后的编号集合缓存 30 分钟（`pr-counts:`）。每条取前 10 条明确关联、最近 10 条交叉引用。只计算明确关联或当前标题、正文确有链接的 CLOSED PR，按小写仓库名和 PR 编号去重。状态冲突的记录不计入。三组都显示 `closed_unmerged_prs_count`，`closed_unmerged_prs_count_complete` 为 false 时正数是下界，null 表示未知。`closed_unmerged_prs_count_truncated` 表示关联窗口或批次预算用尽。计数和详情的时间、窗口可能不同。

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
| `policy owner/repo [--path f] [--text]` | 2 次 GraphQL（仓库里有要看的子目录时 3 次）：平铺列出根目录、`.github/`、`docs/`、`doc/`、`Documentation/`（含 `owner/.github`），只对 PR 模板、contributing、AI、process 这类子目录再列一层（把所有子目录一次展开会在大仓库上撞到 GitHub 的超时），再读文件名像贡献或 AI 政策的文件（按文件名分词匹配，最多 12 个；`docs/` 这类目录里 AI 字样要和 policy / guidelines / usage 之类的词一起出现才算，否则 AI 项目的产品文档会挤掉真正的贡献文件）、PR 模板目录、README 里所有标题与贡献或 AI 规则有关的小节（文档标题和一级标题里的 AI 字样不算，否则 AI 项目的整篇 README 都会被当成规则）和 `--path` 指定的文件；输出文件里的链接（仓库内的解析成可直接传给 `--path` 的路径）。`--path` 只返回所要的文件（否则每次都重复整份 policy）。GitHub 自己的事实也带上：仓库描述、`pull_requests`（`disabled` / `collaborators_only` / `enabled`）、`issues_enabled`（镜像仓库的决定性信息往往只在这里）。没读的也列出来：`not_read`（匹配但超出数量的文件，以及有内容却识别不出标题的 README，可用 `--path` 读取全文）、`other_docs`（行为准则、安全、治理等文档）、`readme_headings`（README 的标题，支持 Markdown、reStructuredText、AsciiDoc 和 Org）；符号链接标 `symlink_to`，内容相同的副本标 `same_as`，fork 和改名标 `fork_of` / `moved_to`（缓存 24h） |
| `maintainers owner/repo` | 1 次 GraphQL，近期 PR、审查和 CODEOWNERS（缓存 30min） |
| `issues owner/repo [--limit n]` | 计数额外 0–4 次 GraphQL。基础列表每 100 个开放 issue 1 次 GraphQL，最多 1000 个（缓存 30min）；带关联 PR、指派人、标签、正文摘要、作者身份；默认完整输出 20 个未标记的。超过 1000 个时 `capped: true`，保留最近更新的；`issues_enabled: false` 表示仓库关闭了 issue |
| `issue owner/repo#n` | 历史证据额外 0–5 次 GraphQL。基础详情 1 次 GraphQL，正文、最近 100 条评论、关联 PR、开放提及、历史 PR 和弱交叉引用（缓存 10min） |
| `mark` / `unmark` / `marks` / `tags` | 0 |

`policy` 把超过 12 个目录上限的路径列在 `not_read`，目录名以 `/` 结尾。`other_docs` 先列本仓库的文档，再列 `owner/.github` 的文档链接；超过 30 个时，`other_docs_truncated` 为真。

`--path` 也接受本仓库文件的 GitHub URL，去掉查询参数和锚点后作为缓存键，一律按 HEAD 读取；URL 里的 ref 不是默认分支时标 `ref_ignored`。ref 可能含斜杠，单看 URL 分不清 ref 和路径，所以除默认分支外都把第一段当作 ref。读不到就标 `missing`，另一种读法对应的已列出文件只写进 `note`，不代为改读。

## 刻意不做的

v0.2 的门禁（gate start / gate pr）、本地 claim 租约、配额预留与共享暂停、策略复核提醒、gate 审计日志、sync/track 索引、doctor、config 文件。
它们都在回答“要不要允许 agent 做某事”，而这个工具要回答的只是“别人已经知道了什么”。需要时 agent 自己用 `gh` 做实时检查即可。

缓存窗口（issue 列表最多 30 分钟）有意保留：不为消除它增加请求，需要最新数据时用 `--refresh`。

`mark` 不校验目标是否存在，也不拒绝 PR 链接（`search issues` 的结果里本来就有 PR）；`skip` 和 `info` 必须带备注，分别说明跳过的原因和要记录的信息。其他状态的备注可选。这些都交给 agent 自己判断。不为极端工况加固：超大编号、只读数据库文件、上百 KB 的备注、读操作不是快照等。
