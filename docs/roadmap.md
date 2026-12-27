# 规划

取舍标准见 [design.md 的“定位和边界”](design.md#定位和边界)。这里只列方向和先后，具体进度以 issue 为准。

## 1. 不误导 agent

输出和描述不一致，或者漏了内容却没有说明的，最先修。

- 缓存：只拿到一部分的搜索结果不该存下来（[#74](https://github.com/freesialuo/contrib-scout/issues/74)）；`GH_HOST` 会把别的服务器的数据混进来（[#82](https://github.com/freesialuo/contrib-scout/issues/82)）。
- 标记：拉取列表期间发生的更新没有提示（[#75](https://github.com/freesialuo/contrib-scout/issues/75)）；认领中的 issue 一有评论就重新出现（[#78](https://github.com/freesialuo/contrib-scout/issues/78)）；重复认领和新认领看不出区别（[#80](https://github.com/freesialuo/contrib-scout/issues/80)）。
- `policy`：读不出的文件显示成空文件（[#87](https://github.com/freesialuo/contrib-scout/issues/87)）；仓库转移后仍用旧组织的规则（[#89](https://github.com/freesialuo/contrib-scout/issues/89)）；reStructuredText 小节被截短（[#84](https://github.com/freesialuo/contrib-scout/issues/84)）；注释掉的小节被当成规则（[#88](https://github.com/freesialuo/contrib-scout/issues/88)）；`.github/` 和 `docs/` 里的 README 没有列出（[#86](https://github.com/freesialuo/contrib-scout/issues/86)）；`--text` 原样输出控制字符（[#77](https://github.com/freesialuo/contrib-scout/issues/77)）。
- 缺少说明：README 标题超过 60 个时（[#91](https://github.com/freesialuo/contrib-scout/issues/91)）；计数失败的原因（[#106](https://github.com/freesialuo/contrib-scout/issues/106)）；看不到非公开的组织成员（[#92](https://github.com/freesialuo/contrib-scout/issues/92)，待核实）。

## 2. 少发请求，多 agent 一起用更稳

- 每打一个标记，下一次列表就重新请求 PR 计数（[#79](https://github.com/freesialuo/contrib-scout/issues/79)）。
- 多个 agent 同时首次启动时可能报数据库被锁（[#76](https://github.com/freesialuo/contrib-scout/issues/76)）。
- 前 100 条搜索结果都打过标记后，`--hide-marked` 就没有结果了（[#81](https://github.com/freesialuo/contrib-scout/issues/81)）。
- 数据库文件对本机其他用户可读（[#83](https://github.com/freesialuo/contrib-scout/issues/83)）。

## 3. 安装和发布

- Windows 二进制依赖 VC++ 运行库（[#93](https://github.com/freesialuo/contrib-scout/issues/93)）。
- CI 检查：cargo-deny 设为必需（[#96](https://github.com/freesialuo/contrib-scout/issues/96)）、glibc 版本（[#98](https://github.com/freesialuo/contrib-scout/issues/98)）、启动器测试（[#99](https://github.com/freesialuo/contrib-scout/issues/99)）。

## 有需要再做

- 句末的文件路径没有进 `links`（[#85](https://github.com/freesialuo/contrib-scout/issues/85)）。原文照常返回，agent 能自己看到。
- 给旧版本发补丁（[#94](https://github.com/freesialuo/contrib-scout/issues/94)）、发布文件的来源证明（[#97](https://github.com/freesialuo/contrib-scout/issues/97)）。

## 不做

- 替 agent 判断或预先标记仓库。
- 门禁、配额、写 GitHub。
- 为少见的文档写法或特意构造的输入增加解析代码。
