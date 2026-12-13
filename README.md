# maypipe

中文 | [English](README.en.md)

像在 Linux 上用 waypipe 一样，把远程 Linux 的 Wayland 程序显示成原生 Mac 窗口。没有常驻程序和主界面，一条命令启动，退出即清理。

![演示：远程 Linux 上的程序显示成 Mac 窗口](docs/demo-zh.webp)

## 安装

```bash
brew install libxkbcommon J-x-Z/tap/waypipe-darwin
cargo install --path crates/maypipe
```

远端需要安装 `waypipe`。

## 使用

除 `--tray` 和 `-d` 外，参数和 `waypipe` 一致（waypipe 的 `-d` 要写成 `--debug`）。另外支持把 ssh 选项写在主机后面（`maypipe ssh user@host -p 2222`），原版 waypipe 这样写进不了 shell。

```bash
maypipe ssh user@host                # 进入远端 shell，在里面启动的图形程序都显示到 Mac
maypipe ssh user@host foot           # 直接启动一个程序
maypipe -c zstd ssh -p 2222 user@host firefox
maypipe --xwls ssh user@host xterm   # X11 程序，远端需要 xwayland-satellite
maypipe --tray ssh user@host wechat  # 把程序的托盘图标放到 Mac 菜单栏
maypipe -d ssh user@host             # 多路复用：在后台保持连接和托盘，之后的命令自动共用
maypipe -d ssh user@host wechat      # 同上，并在后台启动程序，不占着终端
```

不用 ssh 也可以，远端的服务端用 `crates/tunnel` 转发 waypipe 连接，Mac 上用网址连接：

```bash
maypipe -c zstd=6 https://令牌@主机
```

懒猫微服应用「远程微信 Wayland」就是这样做的，见 [lazy-wechat-wayland](https://github.com/microlazy-apps/lazy-wechat-wayland)。

| 按键 | 作用 |
|---|---|
| Cmd+W | 请程序关闭当前窗口 |
| Cmd+Q | 请当前程序关闭所有窗口；再按一次强制断开它，不影响其他程序 |
| Cmd+C / V | 转成 Ctrl+C / V，终端里是 Ctrl+Shift+C / V |
| Cmd+A / X / Z | 转成 Ctrl+A / X / Z（终端里不转换） |

可以复制粘贴文件：在访达里复制，到远端程序里按 Cmd+V（终端里会粘贴出文件在远端的路径）；或者在远端程序里复制，到访达里粘贴。用右键菜单粘贴文件时，要先按过一次 Cmd+V 传好。较大的文件会先问一下，传的时候也可以取消，进度显示在窗口顶部和 Dock 图标上，传好后自动粘贴；传好时正在用别的窗口的话，不会抢焦点，会留一个「粘贴」按钮；合计不能超过 1 GB。ssh 要输密码的主机，先用 `maypipe -d` 连上才能传。也可以把文件从访达直接拖进远端程序的窗口，松手时窗口会切到前面，传好后文件自动放到松手的位置，传的时候可以随便做别的（拖的时候远端程序不会有反应）；反过来，把远端程序里的文件拖到访达，松手后会下载到那个文件夹。文件夹要先压缩才能传。传过的文件留在远端的 `~/.cache/maypipe/files` 和 Mac 的 `~/Library/Caches/maypipe/files`，默认保留 7 天，过期的在下次传文件时删掉。

Mac 顶部的「窗口」菜单可以最小化、最大化、全屏和关闭当前窗口；自绘标题栏的程序（如 GTK），在标题栏上点右键也会弹出它。

一条连接里可以同时开多个程序，每个程序在 Dock 和 Cmd+Tab 里都有自己的名称和图标，图标右下角的粉色小「m」表示它来自远端。图标按远端正在用的图标主题来找。第一次启动某个程序要先取名称和图标，会慢一两秒；之后先用缓存，同时在后台更新。

直接用 Mac 的输入法打中文，远端不需要装。为此会在启动远端程序时去掉 `GTK_IM_MODULE`、`QT_IM_MODULE(S)`；用 `--remote-bin` 自行指定了远端 waypipe 时不处理。

加了 `--xwls` 时，X11 程序也能用 Mac 输入法：GTK 程序需要远端装有 `ibus` 软件包，Qt 程序不用另装。只用到其中的客户端模块，不用启动 ibus，也不影响远端正在用的输入法。

加了 `--tray` 时，程序的托盘图标（如微信）会出现在 Mac 顶部菜单栏右侧：点击打开窗口，右键或按住 Control 点击打开程序自己的菜单。只显示从这次连接启动的程序。有了托盘，有些程序关闭窗口后会留在托盘里，要从菜单退出或按 Cmd+Q。需要远端有 systemd，并且 ssh 不用输密码。用网址连接时也能加 `--tray`，前提是远端的服务端转发了程序的会话总线；这时只给图标名称、不给图片的程序会显示成小怪兽。

经常开同一台机器上的程序时，先运行一次 `maypipe -d ssh user@host`（也可写成 `--daemon`）。之后照常写 `maypipe ssh user@host foot`，会自动共用这条连接；想让程序也在后台运行，就继续加 `-d`，这时看不到程序打印的内容，启动不了就去掉 `-d` 再试。共用的好处：启动更快，要输密码的主机只输一次，托盘也默认开启。共用期间菜单栏一直有一个 maypipe 图标，从它的菜单可以断开，断开时用这条连接的程序会一起关闭。一条连接同时只能开几个程序（ssh 服务器的 `MaxSessions`，默认 10，托盘占 2 个），超过的会自动另开连接。

键盘布局自动跟随 Mac（Dvorak 等），可用 `XKB_DEFAULT_LAYOUT` 强制指定。排查问题时设置 `MAYPIPE_LOG=debug`。

滚动卡顿通常是带宽不够：先试 `maypipe -c zstd=6 ssh ...`（默认 lz4 压得少），还不够再打开下面的 `low_resolution`。

## 配置

`~/.config/maypipe/config.toml`（设了 `XDG_CONFIG_HOME` 则在它下面），可以没有。改动对之后启动的程序生效。

```toml
[display]
low_resolution = true   # 默认 false；Retina 屏上只传四分之一的像素，网络慢时更流畅，文字没那么锐利

[scroll]
trackpad_speed = 1   # 0.1 到 10，默认 1；触控板滚动的倍数，觉得快就调小

# 窗口四周的彩色边框，和本地窗口区分
[border]
enabled = true       # 默认 false
color = "orange"     # red、orange、yellow、green、cyan、blue、purple、pink（默认）或 "#rrggbb"
width = 3            # 1 到 20，默认 3；盖在窗口最外圈的内容上，不改变窗口大小

# 窗口右下角显示远端主机名；查不到时显示 ssh 里写的地址
[watermark]
enabled = true       # 默认 false
opacity = 0.6        # 0 到 1，默认 0.6

[clipboard]
auto_transfer_limit = "2MB"   # 默认 2MB；一次复制的文件合计不超过它就直接传，否则先问；"0" 表示每次都问
keep_days = 7        # 1 到 365，默认 7；传过的文件在两边的缓存目录里保留几天
```

## 限制

- 输入法要求程序支持 Wayland 的 text-input-v3；X11 程序要有 IBus 模块，只支持 XIM 的（如 xterm）不行。
- 画面走共享内存，不适合视频和 3D。
- 托盘图标只支持 StatusNotifierItem 协议，老式的 X11 托盘图标不行。
- 剪贴板支持文本、图片和文件，不支持文件夹和带格式的文本。

## 工作原理

maypipe 是一个运行在 Mac 上的无根（rootless）Wayland 合成器，负责把 Wayland 窗口桥接到 macOS。waypipe 只转发 Wayland 协议，另一头要有合成器来接，Mac 上没有，maypipe 就补在这里：

```
远端程序 → waypipe（远端）→ ssh 或 WebSocket → waypipe（Mac）→ maypipe → macOS
```

- 对远端程序来说，它就是 Wayland 服务端：管理窗口和焦点，把一个窗口里的多层画面合成到一起。
- 它不管整个桌面：每个远端窗口对应一个 Mac 窗口，摆放、层叠和最终显示都由 macOS 负责。
- 其余是两边的互相转换：键盘、输入法、剪贴板、拖放和托盘图标。

它只认 Wayland，X11 程序由远端的 xwayland-satellite 先转成 Wayland。

## 代码结构

- `crates/maypipe`：Mac 上的程序
- `crates/maypipe-web`：在浏览器里显示远端程序，Wayland 服务端和绘制都在网页里，可以直接用 Mac 输入法，剪贴板与 Mac 共用（按 Cmd+V 粘贴，终端里按 Cmd+Shift+V）。构建需要 Node.js
- `crates/tunnel`：用一条 WebSocket 转发多条 socket 连接，不用 ssh 时使用

`crates/maypipe/src` 里，脚本和图标放在用到它们的代码旁边：

```
main.rs          主进程：监听连接、启动 waypipe、信号、退出清理
display.rs       显示进程：每个远端程序一个，连接断开就退出
args.rs          整理交给 waypipe 的参数
config.rs        读取配置文件
i18n.rs          按 Mac 的语言选择中文或英文提示
dbus.rs          IBus 和托盘用的 D-Bus 消息收发

remote/          连接远端
  websocket.rs   不用 ssh，经 WebSocket 连接远端
  shared.rs      多路复用：后台保持共用的 ssh 连接
  app_info.rs    到远端查询程序名称、图标（带缓存）和主机名
  files.rs       和远端互传文件

wayland/         Wayland 服务端
  state.rs       Smithay 协议回调、画面节奏、键盘焦点
  shm.rs         共享内存的边界检查与拷贝

mac/             窗口、绘制和 Dock
  ui.rs          AppKit 视图、窗口代理、菜单；只产生事件
  window.rs      surface 与 NSWindow 的对应、尺寸同步、弹窗定位
  metal.rs       纹理增量上传与合成
  decoration.rs  窗口边框和主机名水印
  notice.rs      窗口顶部带按钮的提示条
  dock.rs        在 Dock 里的名称和图标
  icon.rs        调整图标大小、加角标
  cursor.rs      光标
  drag.rs        在远端程序里拖东西：图标，以及拖到同一程序的其他窗口
  drag_out.rs    把远端程序里的文件拖到访达

input/           输入和剪贴板
  mod.rs         事件 → Wayland 输入
  ime.rs         按键先过 Mac 输入法，决定发文字还是发按键
  text_input.rs  text-input-v3 协议
  ibus.rs        冒充远端的 IBus 输入法，供 X11 程序输入
  keymap.rs      Mac 键码 → evdev 键码
  layout.rs      Mac 键盘布局 → XKB keymap
  clipboard.rs   文本、图片和文件剪贴板
  files.rs       粘贴和拖放文件的流程：先传再交给程序，大文件先问
  notices.rs     传文件时的提示和进度
  drop.rs        文件传好后，在松手的位置重做一次拖放

tray/            托盘
  mod.rs         托盘进程：在远端总线上接收托盘图标
  ui.rs          菜单栏上的图标和菜单
```

显示进程里，协议状态和窗口都只在主线程访问；后台线程只负责等数据。AppKit 回调一律先入队，避免重入。

## 许可证

MIT，见 [LICENSE](LICENSE)。显示窗口时另外启动的 waypipe 是独立的程序，以 GPLv3 授权。

`crates/maypipe-web/static/` 里有两处和别的项目有关：

- `waypipe.ts` 是自己写的，传输格式参考了 [waypipe](https://gitlab.freedesktop.org/mstoeckl/waypipe) 的源码；这套格式的大部分也见于它以 MIT 授权的 C 版本，声明见 `waypipe.COPYING`。
- `us.xkb` 和 `dvorak.xkb` 由 `xkbcli compile-keymap` 从 xkeyboard-config 导出，许可证见 `xkb.COPYING`。
