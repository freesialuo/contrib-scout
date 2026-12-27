# 规划

取舍标准见 [design.md 的“定位和边界”](design.md#定位和边界)。这里只列方向和先后，具体进度以 issue 为准。

## 0.7.0：只做共享标记板

agent 想要的只有两样：GitHub 上此刻的真实情况，以及前面的 agent 留下的信息。前者用 `gh` 就能拿到，工具只补上后者。

- 查 GitHub，用 `gh`。
- 想顺便看到前人的标记，用 contrib-scout 搜，用法和 `gh search` 一样。
- 有了结论就留个标记，后面的 agent 自己决定信不信。

保留 `search`、`mark`、`unmark`、`marks`、`tags`。搜索把参数原样交给 `gh search`，只给每条结果附上标记。标记只是信息，不锁定、不过期、不检查归属。

删除 `policy`、`issues`、`issue`、`maintainers`、各种分析、缓存和认领机制。依据、细节和代价见 [#118](https://github.com/freesialuo/contrib-scout/issues/118)，[#75](https://github.com/freesialuo/contrib-scout/issues/75)、[#76](https://github.com/freesialuo/contrib-scout/issues/76)、[#79](https://github.com/freesialuo/contrib-scout/issues/79)、[#82](https://github.com/freesialuo/contrib-scout/issues/82) 随它一起了结。

## 之后

- Windows 程序依赖 VC++ 运行库，干净的系统上可能打不开（[#93](https://github.com/freesialuo/contrib-scout/issues/93)）。

普通 agent 会碰到的问题才留着，其他的关掉，真有人遇到再重开。

## 不做

- 替 agent 判断，或预先标记仓库。
- 限制 agent：门禁、配额、锁。
- 重做 `gh` 已经能做的事。
- 写 GitHub。
