# JWM Files 本地空间分析与重复文件查找

在 Files 中打开一个本地文件夹，等待列表载入后从工具菜单或 `Ctrl+K` 命令面板选择操作。两个工具均只读，扫描包含隐藏项目，跳过符号链接和其他挂载点。扫描和筛选在后台运行。关闭窗口会取消工作，弹出存储设备时 Files 也会请求取消并等待扫描线程释放目录和文件。

## 按占用大小查找文件

按 `Alt+U` 打开空间分析，也可以点击窗口底部的可用空间。顶部保留当前文件夹整棵目录树的统计，切换计量方式会更新类型占比和排序。

| 计量方式 | 含义 |
|---|---|
| 磁盘占用 | 默认按文件系统报告的普通文件已分配块数排序。稀疏文件可以只占很少空间。目录本身、元数据和共享区块的独占成本未计入。 |
| 文件大小 | 按逻辑长度排序。例如一个长度为 1 GiB、尚未写入数据的稀疏文件，在这一列是 1 GiB。 |

选择文件类型可查看各子目录中该类文件的合计，行内百分比分母为当前文件夹中所选类型的总量。输入名称只筛选当前一级的行。双击文件夹或按 `Enter` 进入下一层，按 `Alt+←` 返回并恢复上一层的筛选、计量方式及仍可识别的文件夹选区。每次进入和返回都会重新扫描。

硬链接的每个名称计入文件数，同一设备和 inode 的大小仅归给首次遇到的名称。不同的遍历顺序可能影响这部分大小归到哪个子目录和类型。进入子文件夹后会在新的统计范围内重新计数。

## 核对同一内容的多个副本

按 `Alt+D` 打开重复文件查找。左侧按额外副本的逻辑大小合计降序排列，右侧列出所选组的全部文件。输入相对路径片段可以选中匹配副本并保留同组的其他路径供比较。也可以复制完整 SHA-256，或用至少 8 位的十六进制片段筛选组。

只比较非空普通文件，每个设备和 inode 保留一个名称。先按大小分组。长度不超过 8 KiB 的候选只读一次，较大文件先比较首尾各 4 KiB，只有样本相同的候选才继续完整读取。每个结果组都要求整份文件的 SHA-256 一致。读取前后复核路径、身份和内容状态，结果只反映扫描时的观察。

重复数据按每组的单份逻辑长度乘以额外副本数估算。稀疏文件、硬链接、压缩和共享区块均会影响实际可释放空间。工具不会删除、移动或合并文件。

## 操作和限制

| 操作 | 效果 |
|---|---|
| `Ctrl+F` | 聚焦筛选框。名称按显示文本匹配，保留原生文件名的字节转义。 |
| `Esc` | 有筛选词时先清空，再按一次关闭窗口。 |
| `Ctrl+R` | 刷新当前报告。扫描中可以点击“取消扫描”。 |
| 列表中的 `Ctrl+C` 或复制路径按钮 | 复制完整路径。遇到含控制字符或无法按 UTF-8 表示的路径，复制可还原字节的文件 URI。 |
| 在文件夹中定位 | 在新标签页中选中核验过的原始项目。若文件或父目录被替换，会保留报告并提示刷新。 |

达到下列范围上限、目录发生变化或有项目无法核对时，报告可能只包含部分结果。窗口会保留“部分结果”标记，可悬停查看原因。可缩小范围后重试。正在执行的系统调用可能延迟取消。

| 工具 | 一次扫描的主要上限 |
|---|---|
| 空间分析 | 250,000 个目录项、8,192 个待处理目录、深度 128 |
| 重复文件查找 | 160,000 个目录项、16,384 个目录、深度 48、100,000 个候选文件、64 MiB 候选相对路径字节 |

两个工具都使用 [File Core](../../crates/jwm_file_core/src) 的本地目录句柄和身份核对机制。共享 [GTK 结果列表](../../crates/jwm_content_ui/src/results.rs) 负责按需生成行、保留选中键和触发键盘动作，Files 负责报告、筛选与定位。中英文界面按 GTK 语言偏好选择。

## 隔离验证

[X11 smoke](../../crates/jwm_files/tests/x11-smoke.sh) 中的 [存储工具验收](../../crates/jwm_files/src/ui_upgrade_acceptance/storage.rs) 在独立 Xvfb 和会话总线上驱动真实按键与鼠标。可在安装 GTK 测试依赖的 Linux 环境从仓库根目录单独执行。

```bash
(
  set -eu
  umask 022
  work=$(mktemp -d)
  trap 'rm -rf -- "$work"' EXIT
  export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
  unset DISPLAY WAYLAND_DISPLAY XAUTHORITY DBUS_SESSION_BUS_ADDRESS
  export HOME="$work" XDG_CONFIG_HOME="$work/config" XDG_DATA_HOME="$work/data"
  export XDG_CACHE_HOME="$work/cache" XDG_STATE_HOME="$work/state" XDG_RUNTIME_DIR="$work/run"
  mkdir -m700 "$XDG_RUNTIME_DIR"
  export GDK_BACKEND=x11 GSK_RENDERER=cairo GTK_A11Y=none GSETTINGS_BACKEND=memory
  export GIO_USE_VFS=local GIO_USE_VOLUME_MONITOR=unix
  cd crates/jwm_files
  dbus-run-session -- xvfb-run -a -s '-screen 0 1280x800x24 -nolisten tcp -noreset' \
    bash -c 'export JWM_FILE_STORAGE_PRIVATE_DISPLAY="$DISPLAY"
      cargo test --locked --bin jwm-files \
        ui_upgrade_acceptance::storage::native_storage_tools_filter_all_rows_and_reveal_verified_native_names \
        -- --exact --ignored --nocapture'
)
```
