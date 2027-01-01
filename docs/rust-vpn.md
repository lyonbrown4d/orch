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

## 对照服务发现结果预览路由

在工作站上设置控制面管理凭据 `ORCH_ADMIN_TOKEN`。仅当本地控制面以客户端凭据兼任管理凭据时，才可用 `ORCH_TOKEN`。网关使用私有 CA 时，用 `ORCH_CA_FILE` 指定 PEM 证书包。将示例地址替换为与 WireGuard 网关同一台机器上的 orch API，确保看到该网关的服务地址。

```sh
orch-vpn --role workstation --config /etc/wireguard/orch-lab.conf routes --server https://gateway.example.org
```

`--server` 默认读取 `ORCH_SERVER`，未设置时使用 `http://127.0.0.1:17443`。非回环地址必须使用 HTTPS。命令只向该网关发送带 Bearer 凭据的 `GET /api/v1/orch-vpn/bootstrap`，拒绝重定向。配置文件留在本地，命令不会调用 WireGuard、改写配置、修改系统路由或设置 DNS。

控制面返回该节点所见的工作负载 DNS 记录。仅列出当前可用的私有 IPv4 地址，相同 IP 的多个端口合并为一条 /32。HTTP 入口、公共地址、回环地址和 IPv6 不会生成建议。示例响应如下。

```json
{
  "backend": "wireguard",
  "dns_zone": "orch",
  "container_routes": ["172.20.0.3/32"],
  "domains": {"db.shop.orch": ["172.20.0.3/32"]}
}
```

命令输出将这份快照与工作站配置文件中的 `AllowedIPs` 比较。正在运行的接口可能仍使用旧配置。

| 字段 | 含义 |
| --- | --- |
| `domains` | 工作负载域名到私有 IPv4 主机路由的对应关系 |
| `allowed_ips` | 配置文件中的现有路由 |
| `covered` | 已由现有主机路由或更大网段覆盖的地址 |
| `missing` | 尚未覆盖的候选 /32，需人工核对可达性、用途及局域网冲突 |
| `conflicts` | 与工作站隧道地址或网关传输端点冲突，不能追加 |
| `unmatched_allowed_ips` | 当前没有匹配工作负载的已有路由。可能包括网关自身、其他业务服务或暂时下线的实例，请勿据此自动删除 |

示例中的 `172.20.0.3/32` 在最小工作站配置下会列入 `missing`。如需授权访问，先核实地址归属和网关转发规则，再将该 /32 手动追加到原有 `AllowedIPs` 并重新执行 `plan`。服务迁移或重建后地址可能改变，需再次核对。

## 路由边界

- 工作站只能指定一个具有 IP 字面量和端口的网关。网关每个 peer 只能声明一个私有 /32。若只访问网关上的服务，可直接使用隧道 IP。业务端仍须鉴权。
- 如需访问容器地址，管理员可将目标私有 /32 追加到工作站 AllowedIPs，并另行在网关配置最小必要的转发、回程路由和防火墙放行。orch-vpn 不开启主机转发，也不管理 NAT 或外部防火墙。
- 只接受规范的私有 IPv4 路由。拒绝重叠、覆盖自身地址或隧道端点的路由，以及默认路由、DNS、脚本钩子、SaveConfig 等扩展。检查与局域网现有路由的冲突仍由管理员负责。
