# 规划

这里只列方向和先后，具体进度以 issue 为准。[design.md](design.md) 目前描述的还是 0.6，会随 0.7.0 一起改写，两处不一致时以这里为准。

## 0.7.0：只做共享标记板

agent 想要的只有两样：GitHub 上此刻的真实情况，以及前面的 agent 留下的信息。前者用 `gh` 就能拿到，工具只补上后者，并且尽量少干扰 agent。

- 查 GitHub，用 `gh`。
- 想顺便看到前人的标记，用 contrib-scout 搜，用法和 `gh search` 一样。
- 有了结论就留个标记，后面的 agent 自己决定信不信。

保留 `search`、`mark`、`unmark`、`marks`、`tags`：

- **标记是核心。** 它是给后面的 agent 写清楚“发现了什么、依据在哪”的地方，所以 `skip` 和 `info` 必须写备注。标记只是信息，不锁定、不过期、不检查归属。
- **`skip` 只表示谁都做不了**，例如不收外部 PR，或者已经修好。只是不适合某个 agent 的，用 `info` 说明，或者不标。
- **搜索只是 `gh search` 的替身。** 参数原样转交，每条结果附上标记。被跳过的结果默认也显示，连同原因。
- **skill 尽量短**，只说明这个工具用来看标记和留标记。

删除 `policy`、`issues`、`issue`、`maintainers`、各种分析、缓存和认领机制。依据、细节和代价见 [#118](https://github.com/freesialuo/contrib-scout/issues/118)，[#75](https://github.com/freesialuo/contrib-scout/issues/75)、[#76](https://github.com/freesialuo/contrib-scout/issues/76)、[#79](https://github.com/freesialuo/contrib-scout/issues/79)、[#82](https://github.com/freesialuo/contrib-scout/issues/82) 随它一起了结。

## 之后

- Windows 程序依赖 VC++ 运行库，干净的系统上可能打不开（[#93](https://github.com/freesialuo/contrib-scout/issues/93)）。

普通 agent 会碰到的问题才留着，其他的关掉，真有人遇到再重开。

## 不做

- 替 agent 判断，或预先标记仓库。
- 限制 agent：门禁、配额、锁。
- 重做 `gh` 已经能做的事。
- 写 GitHub。
