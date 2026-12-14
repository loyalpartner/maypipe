# maypipe

[English](README.md) | 中文

一条命令，把远程 Linux 上的 Wayland 程序显示成原生 Mac 窗口。相当于 Mac 上的 `waypipe`。

![演示：远程 Linux 上的程序显示成 Mac 窗口](docs/demo-zh.webp)

- 每个程序在 Dock 和 Cmd+Tab 里都有自己的名称和图标
- 直接用 Mac 的输入法和键盘布局打字
- 复制粘贴文本、图片和文件，也可以和访达互相拖放文件
- 托盘图标显示在 Mac 菜单栏
- 退出后不留任何后台程序

## 安装

Mac 上（Apple 芯片，macOS 14 或更新版本）：

```bash
brew tap loyalpartner/maypipe https://github.com/loyalpartner/maypipe
brew install loyalpartner/maypipe/maypipe
```

远端不用装任何东西。第一次连接时，maypipe 会把自带的 `waypipe` 传到远端的 `~/.cache/maypipe`（支持 x86_64 和 ARM64 的 Linux），滚动更流畅。想用远端自己装的，加上 `--remote-bin waypipe`。

也可以从源码安装，需要 Rust 和 waypipe-darwin 0.11.3 或更新版本。这样装的不会自动传，要自己在远端安装 `waypipe`：

```bash
brew install libxkbcommon J-x-Z/tap/waypipe-darwin
cargo install --path crates/maypipe
```

## 使用

```bash
maypipe ssh user@host                # 进入远端 shell，在里面启动的图形程序都显示到 Mac
maypipe ssh user@host foot           # 直接启动一个程序
maypipe --xwls ssh user@host xterm   # X11 程序，远端需要 Xwayland
maypipe --tray ssh user@host wechat  # 显示托盘图标，远端需要 systemd，且 ssh 不用输密码
maypipe -d ssh user@host             # 在后台保持连接，之后的命令自动共用
```

其他选项和 `waypipe` 一样，只是它的 `-d` 要写成 `--debug`。更多用法见 `maypipe --help`。

| 按键 | 作用 |
|---|---|
| Cmd+C / V | 复制粘贴，终端里也能用 |
| Cmd+W | 关闭窗口 |
| Cmd+Q | 退出程序，再按一次强制断开 |

### 断开后让程序继续运行

用 `maypipe relay` 启动的程序，退出 maypipe、Mac 睡眠或断网后都会继续运行：

```bash
maypipe relay --xwls ssh user@host wechat   # 启动一个程序
maypipe relay ssh user@host                 # 重新显示所有还在运行的程序，换一台 Mac 也行
maypipe relay list ssh user@host
maypipe relay stop ssh user@host            # 全部结束；后面加上列表里的编号就只结束那一个
```

断网恢复后，窗口会自动回来。打开着的菜单会关掉。从源码安装的还需要远端有 `maypipe-relay`，在那边运行 `cargo install --path crates/maypipe-relay`。

### 小提示

- **滚动卡顿**：先试 `maypipe -c zstd ssh ...`，还不够再打开下面的 `low_resolution`。
- **ssh 要输密码**：先运行一次 `maypipe -d ssh user@host`，之后不用再输。传文件也需要这样。
- **X11 程序用输入法**：GTK 程序需要远端装有 `ibus` 软件包。
- **排查问题**：设置 `MAYPIPE_LOG=debug` 查看日志。

## 配置

写在 `~/.config/maypipe/config.toml`，可以没有。下面都是默认值：

```toml
[display]
low_resolution = false        # 只传四分之一的像素：网络慢时更流畅，文字没那么锐利

[scroll]
trackpad_speed = 1            # 0.1 到 10

[border]                      # 彩色边框，和本地窗口区分
enabled = false
color = "pink"                # red、orange、yellow、green、cyan、blue、purple、pink 或 "#rrggbb"
width = 3

[watermark]                   # 在窗口角落显示远端主机名
enabled = false
opacity = 0.6

[clipboard]
auto_transfer_limit = "2MB"   # 超过这个大小，传之前先问
keep_days = 7                 # 传过的文件保留几天
```

## 限制

- 不适合视频和 3D。
- 不能传文件夹，要先压缩；一次最多传 1 GB。
- 只支持 XIM 的 X11 程序（如 xterm）不能用输入法。
- 不支持老式的 X11 托盘图标。

## 工作原理

`waypipe` 只转发 Wayland 协议，另一头要有合成器来接，而 Mac 上没有。maypipe 就是这个合成器：把每个远端窗口变成一个 Mac 窗口。

```
远端程序 → waypipe → ssh → waypipe → maypipe → macOS
```

仓库里还有 `crates/maypipe-web`，可以改在浏览器里显示远端程序。

## 致谢

maypipe 建立在这些项目之上，非常感谢：

- [Waypipe](https://gitlab.freedesktop.org/mstoeckl/waypipe)（作者 Manuel Stoeckl）：通过网络传输 Wayland 程序；[waypipe-darwin](https://github.com/J-x-Z/waypipe-darwin)（作者 J-x-Z）：让它能在 macOS 上运行
- [Smithay](https://github.com/Smithay/smithay)：maypipe 的合成器用它搭建
- [xwayland-satellite](https://github.com/Supreeeme/xwayland-satellite)（作者 Supreeeme）：运行 X11 程序
- [objc2](https://github.com/madsmtm/objc2)：让 Rust 能调用 macOS 的接口

## 许可证

[MIT](LICENSE)。waypipe 是独立的程序，以 GPLv3 授权。`crates/maypipe-web/static` 里有参考 waypipe 和取自 xkeyboard-config 的内容，见那里的 `COPYING` 文件。
