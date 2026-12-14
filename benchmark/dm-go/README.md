# dm-go（官方 go-dm）基准测试说明

使用官方 go-dm（/Users/sunxia/git-project/go-dm/dm，module `dm`）。

上游仓库有两处无法直接编译的问题，本基准通过本地修补副本 /tmp/go-dm-fixed 构建：

1. 根包内多个文件自引用 `import "dm"`（create.go、dm.go，从 gorm-dameng 扩展拷贝时残留）——删除该 import，`dm.Xxx` 自引用改为包内直接引用。
2. `security/` 缺少 darwin 实现（`zzg_linux.go` 为 linux build tag）——新增 `zzg_darwin.go` 桩（基准走明文登录，桩不被执行）。
