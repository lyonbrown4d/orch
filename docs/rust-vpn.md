# orch-vpn：可选的 WireGuard 组网

本工具供管理员在开发机与网关之间建立显式的 IPv4 路由。普通任务执行无需安装 WireGuard。网关和工作站分别运行一次命令，数据包交给系统 WireGuard。此版本不支持早期 Go 实验版的 encap-v0 协议，也不会从 orch API 下载密钥或自动修改 DNS。

## 准备

| 平台 | 条件 |
|---|---|
| Windows | 官方 WireGuard 安装在 `C:\Program Files\WireGuard`。使用管理员终端，配置文件保存在管理员和 SYSTEM 可访问的受保护本地目录。仅支持明文 `.conf`，不读取 `.conf.dpapi` |
| Linux | 系统提供 WireGuard、`wg` 和 `wg-quick`。建议把配置放在 `/etc/wireguard/`，文件归 root，权限 0600。父目录归 root 且禁止组或其他用户写入 |
| macOS | 安装官方 WireGuard 工具及其用户态依赖，确保 `wg-quick` 可运行。配置权限同 Linux |

先在各端按 [WireGuard 官方说明](https://www.wireguard.com/quickstart/)生成独立密钥对，仅交换公钥。不要将包含私钥的文件放入项目工作区或提交到 Git。配置文件名须为 `orch-NAME.conf`，NAME 为 1–10 个小写字母、数字或连字符。选用空闲的专用名称，避免与其他接口或服务同名。

## 最小双端示例

以下尖括号内容需替换为本机私钥和对端公钥。文档地址 `192.0.2.50` 需替换为工作站实际可达的网关地址。示例仅允许互访隧道地址。

网关上的 `orch-lab.conf`

```ini
[Interface]
Address = 10.91.0.1/32
PrivateKey = <gateway-private>
ListenPort = 51820

[Peer]
PublicKey = <workstation-public>
AllowedIPs = 10.91.0.2/32
```

工作站上的 `orch-lab.conf`

```ini
[Interface]
Address = 10.91.0.2/32
PrivateKey = <workstation-private>

[Peer]
PublicKey = <gateway-public>
Endpoint = 192.0.2.50:51820
AllowedIPs = 10.91.0.1/32
PersistentKeepalive = 25
```

## 管理

先在两端分别检查路由。plan 只读取本地配置，不检查系统工具、已有接口、权限或远端连通性。

```sh
orch-vpn --role gateway --config /etc/wireguard/orch-lab.conf plan
orch-vpn --role workstation --config /etc/wireguard/orch-lab.conf plan
```

确认计划后，在相应的授权终端运行。Linux 和 macOS 的 start、status、stop 要求 root 身份。Windows 改用受保护的本地盘绝对路径。

```sh
# 网关
orch-vpn --role gateway --config /etc/wireguard/orch-lab.conf start
# 工作站
orch-vpn --role workstation --config /etc/wireguard/orch-lab.conf start
orch-vpn --role workstation --config /etc/wireguard/orch-lab.conf status
# 用完后，分别在工作站和网关执行
orch-vpn --role workstation --config /etc/wireguard/orch-lab.conf stop
orch-vpn --role gateway --config /etc/wireguard/orch-lab.conf stop
```

status 返回每个活动 peer 最近一次握手的 Unix 秒数。0 表示尚无握手。启动成功仅说明系统工具接受了操作，握手时间也不能代替服务健康检查。Windows start 会安装持久的 [WireGuard 隧道服务](https://github.com/WireGuard/wireguard-windows/blob/master/docs/enterprise.md)，stop 按接口名卸载它。Unix 端调用 wg-quick up/down。停用前保留原配置，修改或轮换密钥时先停再改。如果配置丢失，使用系统 WireGuard 管理工具清理接口。

## 路由边界

- 工作站只能指定一个具有 IP 字面量和端口的网关。网关每个 peer 只能声明一个私有 /32。若只访问网关上的服务，可直接使用隧道 IP。业务端仍须鉴权。
- 如需访问容器地址，管理员可将目标私有 /32 追加到工作站 AllowedIPs，并另行在网关配置最小必要的转发、回程路由和防火墙放行。orch-vpn 不开启主机转发，也不管理 NAT 或外部防火墙。
- 只接受规范的私有 IPv4 路由。拒绝重叠、覆盖自身地址或隧道端点的路由，以及默认路由、DNS、脚本钩子、SaveConfig 等扩展。检查与局域网现有路由的冲突仍由管理员负责。
