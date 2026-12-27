# 规划

取舍标准见 [design.md 的“定位和边界”](design.md#定位和边界)。这里只列方向和先后，具体进度以 issue 为准。

## 之后

- Windows 程序依赖 VC++ 运行库，干净的系统上可能打不开（[#93](https://github.com/freesialuo/contrib-scout/issues/93)）。

普通 agent 会碰到的问题才留着，其他的关掉，真有人遇到再重开。

## 不做

- 替 agent 判断，或预先标记仓库。
- 限制 agent：门禁、配额、锁。
- 重做 `gh` 已经能做的事。
- 写 GitHub。
