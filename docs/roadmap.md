# 规划

取舍标准见 [design.md 的“定位和边界”](design.md#定位和边界)。这里只列方向和先后，具体进度以 issue 为准。

agent 的常见流程是：搜索 issue → 看这个 issue 和它的仓库 → 读 `policy` → 用 `--grep` 细查 → 打标记。普通 agent 走这条路会碰到的问题才留着，其他的关掉，真有人遇到再重开。

## 1. 不误导 agent

- `GH_HOST` 会把别的服务器的数据混进来（[#82](https://github.com/freesialuo/contrib-scout/issues/82)）。
- 拉取列表期间发生的更新没有提示（[#75](https://github.com/freesialuo/contrib-scout/issues/75)）。

## 2. 少发请求，多 agent 一起用更稳

- 每打一个标记，下一次列表就重新请求 PR 计数（[#79](https://github.com/freesialuo/contrib-scout/issues/79)）。
- 多个 agent 同时首次启动时可能报数据库被锁（[#76](https://github.com/freesialuo/contrib-scout/issues/76)）。

## 3. 安装和测试

- Windows 程序依赖 VC++ 运行库，干净的系统上可能打不开（[#93](https://github.com/freesialuo/contrib-scout/issues/93)）。
- 启动器测试在 Windows 上偶尔失败（[#99](https://github.com/freesialuo/contrib-scout/issues/99)）。

## 不做

- 替 agent 判断或预先标记仓库。
- 门禁、配额、写 GitHub。
- 解析文档的格式和结构。`policy` 只按文件名找、按关键词搜，原文照给。
