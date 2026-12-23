The configs, proxy_global and connections_empty fixtures were recorded on
Linux arm64 with Mihomo Meta v1.19.35. The controller listened on loopback,
with mode rule, TUN off and a single Proxy selector with DIRECT and REJECT.
After selecting Proxy in GLOBAL, GET /configs, /proxies/GLOBAL and
/connections returned these objects. The volatile memory count is omitted.
The two active connections in connections.json are synthetic.
