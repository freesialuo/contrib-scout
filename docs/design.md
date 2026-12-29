# 设计

## 定位和边界

contrib-scout 是一台机器上所有 agent 共用的标记板。找开源贡献的 agent 只想要两样东西：GitHub 上此刻的真实情况，以及前面的 agent 留下的结论。前者 `gh` 已经能给，工具只补上后者。

- 查 GitHub，用 `gh`。
- 想顺便看到前人的标记，用 `contrib-scout search`，用法和 `gh search` 一样。
- 有了结论就留个标记，后面的 agent 自己决定信不信。

几条定下来的原则：

- **标记是核心。** 它是给后面的 agent 写清楚“发现了什么、依据在哪”的地方，所以 `skip` 和 `info` 必须写备注。标记只是信息，不锁定、不过期、不检查归属。
- **`skip` 只表示哪个 agent 都做不了**，例如禁止 AI、不收外部 PR，或者已经修好。只是不适合某个 agent 的，用 `info` 说明，或者不标。
- **搜索只是 `gh search` 的替身**，为的是顺路看到标记。参数原样转交，每条结果附上标记。被跳过的结果默认也显示，连同原因。
- **尽量少干扰 agent。** skill 也尽量短：怎么看标记、怎么留标记，再加上配合使用的 `gh` 命令。

取舍只有一条：两种做法都行时，选代码少的那个。工具从 `gh` 接手的部分和 `gh` 保持一致，只多出标记。

## 命令

| 命令 | 作用 |
| --- | --- |
| `search repos`、`search issues` | 把参数原样交给 `gh search`，给每条结果附上标记 |
| `annotate issues` | 给标准输入里已有的 issue 列表附上标记，不调用 `gh` |
| `mark`、`unmark` | 写标记、删标记 |
| `marks`、`tags` | 列出标记和用过的标签 |

除搜索外不访问 GitHub，也从不写 GitHub。

## 不做的事，以及原因

以下数字是 2026-12-27 在 0.6 上量的，细节见 [#118](https://github.com/freesialuo/contrib-scout/issues/118)。

- **不替 agent 读 GitHub。** 0.6 的 `policy`、`issues`、`issue`、`maintainers` 都删了。负责“解读”的部分什么也没读出来：131 条维护者发言里没有识别出一个立场，49 个历史 PR 里没有识别出一个关闭原因，却占了 `issue` 输出的 43%。贡献指南 GitHub 自己就能找到：抽查的 71 个仓库里 67 个有指南，`community/profile` 全部给出了位置。这些事 agent 用几条 `gh` 命令做得更好，命令写在 [skill](../skills/contrib-scout/SKILL.md) 里。
- **不缓存。** 一次搜索约 1 秒，缓存省不了多少，却会给出过时的数据。有 1,300 个 open issue 的仓库，0.6 第一次列出用了 52 秒。代价是每次搜索都是一次请求，而 GitHub 的搜索限额（每分钟 30 次）是同一账号下所有 agent 共用的。
- **不认领、不加锁。** `wip` 只表示“我正在做这个”，不过期、不能续期、不检查是谁写的。任何人都可以覆盖或删除任何标记，后写的生效。代价是两个 agent 可能同时做同一个 issue，只有去看才会发现对方的 `wip`。所以 skill 要求在开 PR 之前再查一次标记和 PR。想避免覆盖或删掉别人刚写的标记，可以自愿带上自己读到的情况：`mark --if-unchanged`、`unmark --if-unchanged` 和 `mark --file` 条目里的 `if_unchanged` 带上读到的那条标记，`mark --if-unmarked` 表示读到时没有标记。写事务里逐字段比较，不一致就什么也不改，报错并附上当前标记。这些都不是锁，默认仍是后写的生效。
- **不判断，不预先标记，不限制，不写 GitHub。** 没有门禁、配额和锁，标记只由 agent 写。工具不计算“标记之后有没有变化”：`marked_at` 和结果的 `updatedAt` 默认都在输出里，由 agent 自己比较。
- **只支持 github.com。** 标记里不存主机名，所以 `gh` 一律以 `GH_HOST=github.com` 运行，否则另一台服务器上的同名仓库会带上不属于它的标记。

## 向后兼容

0.7.0 大幅改动了命令和输出，简化了新建数据库的结构。命令行、输出和数据文件的向后兼容范围从 0.7.0（含）开始。更早的版本不再保证兼容，无需为它们另加兼容逻辑或专门验证。

## 数据模型

新建的 SQLite 文件（默认在用户数据目录下的 `state.db`，可用 `--db` 或 `CONTRIB_SCOUT_DB` 指定）里只有一张表：

```sql
CREATE TABLE marks (
    repo      TEXT NOT NULL,      -- 小写的 owner/repo
    number    INTEGER NOT NULL,   -- 0 表示仓库本身
    status    TEXT NOT NULL,      -- skip / shortlist / info / wip
    note      TEXT NOT NULL,
    tags      TEXT NOT NULL DEFAULT '[]',   -- JSON 字符串数组
    agent     TEXT NOT NULL,
    marked_at INTEGER NOT NULL,   -- unix 秒，由 SQLite 取当前时间；一次写入的所有目标时间相同
    PRIMARY KEY (repo, number)
);
```

| 状态 | 含义 |
| --- | --- |
| `skip` | 哪个 agent 都做不了，例如禁止 AI、不接受外部 PR，或者已经修好 |
| `info` | 值得知道的事 |
| `shortlist` | 看起来值得做 |
| `wip` | 我正在做这个 |

没有哪个状态是限制。搜索默认什么都不隐藏：`--hide-marked` 略去自身或所在仓库标记为 `skip` 的结果，`--only-unmarked` 再略去自身有任何标记的结果。issue 自身没有标记时，仓库的 `info`、`shortlist` 或 `wip` 不会让它被略去，`repo_mark` 照常附上。两个都写时按 `--only-unmarked` 处理。它们只过滤 `gh` 返回的结果，不补取，略去的数量写到 stderr。

一个目标最多一个标记，后写的生效。写标记的规则：必须有 agent 名；`skip` 和 `info` 必须有备注；备注和 agent 名是不含控制字符的一行；标签转小写、排序、去重。

撤回一组标记时，`unmark --file` 读取保存的 `.marks` 数组。数组不能为空，每个目标只出现一次，六个字段都要保留原值。程序在同一个写事务里逐条比较并删除，只处理数组中的目标。哪怕同一秒里只改了备注或标签，或某条标记已被删除，整批都会回滚。成功时 `removed` 按文件顺序列出删掉的标记。

## 几个不显然的决定

- **搜索参数交给 `gh`。** 程序在交给 clap 之前，先在 `search repos` 或 `search issues` 之后插入一个 `--`，所以 `--agent` 和 `--db` 必须写在 `search` 之前。识别自己的选项时，程序把 `gh` 已知的带值选项和后面的值放在一起，例如 `--label --help` 搜索名为 `--help` 的标签。`gh` 新增的选项也照常转交。遇到像选项的值，用 `--flag=value` 写清楚。两个过滤选项 `--hide-marked` 和 `--only-unmarked` 必须写在 agent 的 `--` 之前，写在后面会报错，否则 `gh` 会把它们当成搜索词。只有过滤选项或分隔符的空搜索也会报错。
- **加字段而不是换字段。** `gh` 会合并重复的 `--json`，所以程序只在前面加一个 `--json`：agent 没写 `--json` 时是 `gh` 默认显示的列加 `url`，写了就只加能确定结果身份的字段（`fullName`，或 `repository` 和 `number`）。
- **做不了的事报错，不加代码去凑。** 启用 `--web` 或 `-w`（包括 `--web=true` 和 `-w=1`）在运行 `gh` 之前就报错，并指向 `gh search ... --web`。`--jq` 和 `--template` 在 `gh` 里面执行，早于附加标记，所以按标记做其他筛选要用管道处理 contrib-scout 的输出；它们可以把输出改成任何样子，程序不解析表达式，只要求输出仍是带有身份字段的对象数组，否则报错并给出同样的建议。
- **`gh` 的意外写进 skill，不写进程序。** 实际使用中遇到的问题（例如 timeline 会列出 fork 里的 PR），由 skill 提醒 agent。
- **输出和 `gh` 一致。** 搜索输出是 `gh` 在管道里打印的那种单行 JSON 数组，键按字母排序。`gh` 的报错原样转述；它在用法错误后打印的整段帮助会被去掉。
- **升级到 0.7.0 时的旧文件处理。** 当时没有迁移 0.3 到 0.6 的数据库，只按列名读写 `marks` 表，不改 `user_version`，不动缓存表，0.6 仍然可以打开它。覆盖标记用 `INSERT OR REPLACE`，这样 0.6 的 `seen_at` 列会变回 NULL，0.6 不会把新标记当成是对着旧副本写的。0.7.0 新建的文件只有 `marks` 表，`user_version` 是 11，0.6 会拒绝它并提示升级。遇到 0.2 及更早的数据库，0.7.0 会报错退出，保留原文件。
- **不切换到 WAL。** 0.6 的并发报错（[#76](https://github.com/freesialuo/contrib-scout/issues/76)）只出在把新文件切到 WAL 的那一步。没有缓存就不需要 WAL，所以新文件保持 SQLite 的默认模式，旧文件保持原来的模式。写操作一开始就取写锁（`BEGIN IMMEDIATE`），遇到锁最多等 30 秒。测试让 24 个进程同时在新文件和 0.6 的文件上写标记。
