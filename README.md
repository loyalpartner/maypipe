# maypipe

像在 Linux 上用 waypipe 一样，把远程 Linux 的 Wayland 程序显示成原生 Mac 窗口。没有常驻程序和主界面，一条命令启动，退出即清理。

## 安装

```bash
brew install libxkbcommon J-x-Z/tap/waypipe-darwin
cargo install --path .
```

远端需要安装 `waypipe`。

## 使用

参数和 `waypipe` 一致。另外支持把 ssh 选项写在主机后面（`maypipe ssh user@host -p 2222`），原版 waypipe 这样写进不了 shell。

```bash
maypipe ssh user@host                # 进入远端 shell，在里面启动的图形程序都显示到 Mac
maypipe ssh user@host foot           # 直接启动一个程序
maypipe -c zstd ssh -p 2222 user@host firefox
maypipe --xwls ssh user@host xterm   # X11 程序，远端需要 xwayland-satellite
```

| 按键 | 作用 |
|---|---|
| Cmd+W | 请程序关闭当前窗口 |
| Cmd+Q | 请程序关闭所有窗口；再按一次强制断开 |
| Cmd+C / V | 转成 Ctrl+C / V，终端里是 Ctrl+Shift+C / V |
| Cmd+A / X / Z | 转成 Ctrl+A / X / Z（终端里不转换） |

键盘布局自动跟随 Mac（Dvorak 等），可用 `XKB_DEFAULT_LAYOUT` 强制指定。排查问题时设置 `MAYPIPE_LOG=debug`。

## 限制

- 不支持中文输入法。
- 画面走共享内存，不适合视频和 3D。
- 剪贴板只支持文本。

## 代码结构

```
args.rs       整理 ssh 参数顺序
main.rs       启动 waypipe、信号、退出清理
state.rs      Smithay 协议回调、画面节奏、键盘焦点
window.rs     surface 与 NSWindow 的对应、尺寸同步、弹窗定位
metal.rs      纹理增量上传与合成
shm.rs        共享内存的边界检查与拷贝
ui.rs         AppKit 视图、窗口代理、菜单；只产生事件
input.rs      事件 → Wayland 输入
keymap.rs     Mac 键码 → evdev 键码
layout.rs     Mac 键盘布局 → XKB keymap
clipboard.rs  文本剪贴板
cursor.rs     光标
dock.rs       Dock 图标的显示与获取
find_icon.sh  在远端查找程序图标的脚本
```

协议状态和窗口都只在主线程访问；后台线程只负责等数据。AppKit 回调一律先入队，避免重入。
