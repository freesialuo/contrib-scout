# 规划

取舍标准见 [design.md 的“定位和边界”](design.md#定位和边界)。这里只列方向和先后，具体进度以 issue 为准。

## 0.7.0：做减法

工具只做两件事：同一个 GitHub 请求只发一次，以及让每个 agent 都看到别人留下的结论。一项功能该不该留，这样分：

- 对每个 agent 都一样的，缓存。
- 查起来费劲、别人也用得上的结论，由 agent 写成标记。
- 取决于 agent 这次想做什么的，由 agent 临场判断。

按这个标准，保留 `search`、`issue`、`mark`、`unmark`、`marks`、`tags`，删除 `policy`、`issues`、`maintainers`、历史 PR 讨论和计数、维护者立场，以及相近标签提示。规则文件和历史 PR 由 agent 用 `gh` 查，skill 里给出现成命令。依据、步骤和代价见 [#118](https://github.com/freesialuo/contrib-scout/issues/118)。

[#75](https://github.com/freesialuo/contrib-scout/issues/75) 和 [#79](https://github.com/freesialuo/contrib-scout/issues/79) 随 #118 一起解决，不单独修。

## 之后

这几项和保留下来的部分有关，随时可以修：

- 多个 agent 同时首次启动时可能报数据库被锁（[#76](https://github.com/freesialuo/contrib-scout/issues/76)）。
- `GH_HOST` 会把别的服务器的数据混进来（[#82](https://github.com/freesialuo/contrib-scout/issues/82)）。
- Windows 程序依赖 VC++ 运行库，干净的系统上可能打不开（[#93](https://github.com/freesialuo/contrib-scout/issues/93)）。

普通 agent 会碰到的问题才留着，其他的关掉，真有人遇到再重开。

## 不做

- 替 agent 判断或预先标记仓库。
- 门禁、配额、写 GitHub。
- 解析文档的格式和结构。
- 转发任意 GraphQL 或 REST 请求的通用命令。少见的查询各写各的，缓存很难共用，直接用 `gh` 就行。
