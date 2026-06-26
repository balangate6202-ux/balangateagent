# SearXNG —— agent 的自托管联网搜索后端

agent 的 `web_search` 工具走一个**本机自托管的 SearXNG**(免 API key、JSON 接口、自适应引擎路由)。
目前需手动起一次容器;后续会做进 app 首运自动布置。

## 一次性安装

```sh
# 1) 配置目录(app 默认在这里找)
mkdir -p "$LOCALAPPDATA/DesktopAgent/searxng"
cp settings.yml "$LOCALAPPDATA/DesktopAgent/searxng/settings.yml"

# 2) 把 secret_key 换成随机值
python -c "import secrets;print(secrets.token_hex(32))"   # 填进 settings.yml 的 server.secret_key

# 3) 拉镜像(Docker Hub 被墙时用国内镜像源)
docker pull docker.m.daocloud.io/searxng/searxng
docker tag  docker.m.daocloud.io/searxng/searxng searxng/searxng

# 4) 起容器(开机自启;配置目录挂进去)
docker run -d --name desktop-agent-searxng --restart unless-stopped \
  -p 8080:8080 \
  -v "$LOCALAPPDATA/DesktopAgent/searxng:/etc/searxng" \
  searxng/searxng
```

## 验证

```sh
curl "http://127.0.0.1:8080/search?q=test&format=json&engines=bing,baidu" -H "Accept: application/json"
```
返回 JSON 且 `results` 非空即可。

## agent 侧配置(可选环境变量)

- `SEARXNG_URL`   —— 实例地址,默认 `http://127.0.0.1:8080`
- `SEARXNG_ENGINES` —— 引擎集,默认 `bing,duckduckgo,brave,baidu,sogou,quark,360search`

## 自适应路由说明

`settings.yml` 给国际引擎(bing/ddg/brave)单独配了 `proxies`(走宿主 Clash `host.docker.internal:7897`),
CN 引擎(baidu/sogou/quark/360search)直连。某条路被限流/CAPTCHA 时另一条仍出结果。
- 代理出口 IP 被搜索引擎限流 → 换 Clash 节点(换出口 IP)即恢复。
- 端口 7897 是本机 Clash 的混合代理端口;按你的实际代理端口改 `settings.yml`。
