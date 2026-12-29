# 在本机复测 JWM 远控弱网表现

测试在两个临时 Xvfb 显示器之间运行真实的 `jwm-remote host` 和
`jwm-remote connect`。默认使用本机回环代理，指定丢包率后改用独立网络命名空间。
脚本使用临时密钥、临时用户目录、合成画面和测试数据，不会读取日常桌面或系统剪贴板。

## 运行

需要 Python 3.11 或更新版本、python-xlib、Xvfb、X11 核心字体。
包含剪贴板测试时还需要 xclip。以下命令在仓库根目录运行。

```bash
cargo build --locked -p jwm --no-default-features \
  --features backend-wayland-nested,backend-x11rb,remote-wayland,remote-direct \
  --bin jwm-remote
python3 -B scripts/test-remote-fault-proxy.py
python3 -B scripts/test-remote-weak-link.py target/debug/jwm-remote \
  --rtt 120 --kbit 2000 --rows 64 --warmup 4 --seconds 8 --bursts 4
```

参数中的 `--rtt` 是双向传播延迟之和，单位为毫秒。`--kbit` 分别限制每个方向的
千比特每秒。代理的 `--pipelined` 模式按字节数计算发送时间，允许前后两块的
传播时间重叠，避免每个读取块都额外阻塞一个单程延迟。普通代理命令默认仍逐块等待。

对比两个版本时，用相同的特性、编译模式和测试脚本，交替运行两个二进制。
尽量在空闲机器上至少重复三次，分别比较各轮的中位数。保留每轮输出以检查尾延迟。
可用 `--telemetry /tmp/jwm-host.jsonl` 额外记录主机端阶段统计，每轮指定独立文件。

| 场景 | RTT 毫秒 | 每向 kbit/s | 滚动行高像素 | 预热秒数 | 采样秒数 | 连续复制组数 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 文本滚动并交替复制 | 120 | 2000 | 64 | 4 | 8 | 4 |
| 全屏滚动，包含画质自适应的起步阶段 | 180 | 1200 | 360 | 0 | 12 | 0 |
| 长往返延迟 | 200 | 2000 | 48 | 4 | 8 | 0 |
| 快速回环对照 | 0 | 100000 | 96 | 2 | 6 | 0 |
| 传文件时改复制文本（加 `--replace-file`） | 150 | 1280 | 48 | 2 | 20 | 2 |

最后一组会在临时目录生成 2 MiB 文件，只为这次连接开启双向文件共享，
每组复制该文件 50 ms 后开始连续复制文本。它检查最后一次复制能否送达。
完整文件校验、取消和断线清理另用 `scripts/test-remote-managed-clipboard.py` 验证。

## 同时测丢包、滚动和文件完整性

Linux 上还需要允许 `unshare -Urn` 创建用户和网络命名空间，并提供 `ip` 命令
和可访问的 `/dev/net/tun`。脚本在新命名空间内创建 TUN 接口，使用
`192.0.2.1` 和 `192.0.2.2` 建立单条 TCP 连接。不会修改宿主机的路由或网卡。
缺少运行条件时会报错，省略 `--loss-percent` 可单独测回环代理。

```bash
python3 -B scripts/test-remote-packet-link.py
python3 -B scripts/test-remote-weak-link.py target/debug/jwm-remote \
  --file-mib 8 --file-from-host --rtt 240 --kbit 8000 --rows 80 \
  --warmup 2 --seconds 16 --loss-percent 0.1 --seed 33
```

- `--loss-percent 0.1` 表示按 0.1% 的概率丢弃 TCP 数据包。握手、纯 ACK、
  FIN 和 RST 不参与随机丢包。两个方向独立限速并计入包头，丢弃的包也占用带宽。
  用 `--loss-percent 0` 在同一 TUN 环境做无损对照。
- `--seed` 固定双向随机序列。分包和调度会影响实际包数，每轮都应检查
  `link.client_to_server.dropped`、`link.server_to_client.dropped` 和内核统计的
  `link.retransmitted`。重传次数可以与丢包数不同。
- `--file-mib` 生成 1 到 128 MiB 可复现的测试数据，不能与 `--bursts` 同用。
  默认从查看器向主机发送，加 `--file-from-host` 可让文件和画面共用下行带宽。
  脚本检查接收端的暂存路径及 SHA-256，一致后才算成功。`clipboard.elapsed_ms`
  计到接收端能读出文件 URI，不含校验时间。若 `ready_during_motion` 为假，
  文件在滚动停止后才就绪。大文件或低速链路可调大 `--seconds`，保证覆盖整个传输。

## 读数

源端以 30 FPS 更新 640×360 画面，将滚动文字、序号和反码一起复制到根窗口。
查看器使用 JPEG 和原始尺寸。脚本每隔约 4 ms 读取查看器窗口的标记区。
重复帧不会重复计数。退出前必须看到源端最终序号，且主机和查看器都正常退出。

- `visible_fps` 表示采样期间每秒观察到的新序号数。对照 `source_frames`
  可以检查源端是否也受 CPU 争用影响。后者包含预热阶段。
- `age_ms` 从源端开始绘制该序号计到查看器窗口首次读出它，包含绘制、捕获、
  编解码、网络、查看器呈现和本机采样的开销。
- `gap_ms` 是相邻可见新帧之间的间隔。`longest_freeze_ms` 还把采样窗口
  开头和结尾没有新画面的时间算在内。帧龄降低时，帧间隔仍可能波动。
- `quality_changes` 列出会话内自适应 JPEG 质量调整后的值，用来区分
  更快降低画质和同画质下的提速。
- `--bursts` 每组连续复制六次 UTF-8 文本。最后一次的内容必须在对端
  完整可读，250 ms 后两端仍须一致，才会交换方向。`last_copy_ms` 包含
  xclip 的启动与轮询开销。`verified_during_motion` 为假表示该组验证
  延续到了滚动结束后。双端同时复制仍可能交叉覆盖，这个测试只验证交替复制。

回环代理覆盖受限带宽、固定延迟和应用层排队。TUN 模式额外覆盖随机数据包丢失
及内核 TCP 重传。两者都无法复现真实无线环境中的突发干扰、GPU 扫描输出或
物理输入设备延迟。原生 Wayland 和双机体验
需分别验证，参见[远控工作负载基准](remote-workload-benchmark.md)。
