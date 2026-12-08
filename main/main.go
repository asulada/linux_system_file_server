package main

import (
	"embed"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"os"
	"regexp"
	"strings"
	"sync/atomic"
	jwt "system_file_server/auth"
	logConfig "system_file_server/logger"
	"time"

	"github.com/gin-gonic/gin"
	"github.com/spf13/viper"
	"go.uber.org/zap"
)

//go:embed static/*
var staticFiles embed.FS
var (
	logger     *zap.SugaredLogger
	selfConfig Config
	fileSystem *FileSystemIndex
	re         = regexp.MustCompile(`^[^\p{L}\p{N}]+|[^\p{L}\p{N}]+$`)
)

type SkipConfig struct {
	Replace string            `mapstructure:"replace" json:"replace"`
	Urls    map[string]string `mapstructure:"urls" json:"urls"`
}

type Config struct {
	Log           logConfig.LogConfig
	Roots         []string
	DumpPath      string
	Account       string
	Password      string
	JwtSecret     string `mapstructure:"jwtSecret"`
	ExcludeSuffix []string
	WalPath       string
	WALThreshold  int64
	Skip          SkipConfig `mapstructure:"skip"`
	// InnerAddr 内部接口监听地址（免 token）。默认只监听本机回环，
	// 需要被同网段/容器内其他服务调用时改成 0.0.0.0:9103，并在防火墙上限制来源。
	InnerAddr string `mapstructure:"innerAddr"`
	// WatchAttrib 是否监听 IN_ATTRIB（chmod / chown / utimensat）。
	// 默认 false：这类事件量大且绝大多数不改变 size/mtime，只会白白消耗事件队列。
	// 只有确实需要感知「纯改时间戳」类工具（rsync -t、tar 解包回写时间）时才打开。
	WatchAttrib bool `mapstructure:"watchAttrib"`
	// MaxDeltaFiles 允许累积的增量快照文件数，超过就合并成新基线。
	// 合并一次要重写全量索引，节点越多越贵；调小则基线更新更勤、单次重写更小。
	MaxDeltaFiles int `mapstructure:"maxDeltaFiles"`
	// DeltaMergeRatio 增量文件总量超过基线的 1/N 就合并，默认 4（即 1/4）。
	DeltaMergeRatio int `mapstructure:"deltaMergeRatio"`
	// HistoryEnabled 是否记录删除历史，默认 false。
	// 关闭时完全不打开 SQLite 库、不产生任何写入，/filess/history 返回 503。
	HistoryEnabled bool `mapstructure:"historyEnabled"`
	// HistoryPath 删除历史的 SQLite 库路径，默认 ./deleted.db；置空则关闭该功能。
	// 单独一个库文件：index.db 是定长快照，加表就得升版本、触发全量重扫。
	HistoryPath string `mapstructure:"historyPath"`
	// HistoryRetentionDays 删除历史保留天数，默认 30，每日 3 点清理过期记录。
	HistoryRetentionDays int `mapstructure:"historyRetentionDays"`
	// MountCheckInterval 挂载状态采样周期（秒），默认 60。
	// 卸载瞬间的冻结是事件驱动的（IN_UNMOUNT），不受这个值影响；
	// 它只决定「盘挂回来之后最多多久把 watch 接上」以及稳态下的 stat 频率。
	// 本地盘用默认值够；挂的是网络盘、要求恢复更快可调小到 10。
	MountCheckInterval int `mapstructure:"mountCheckInterval"`
	// NgramBackend 倒排索引后端：memory（内存 roaring 位图，默认）或 sqlite。
	// sqlite 落在磁盘上，内存占用大幅下降、重启可复用，但单次查询慢一个量级。
	NgramBackend string `mapstructure:"ngramBackend"`
	// NgramPath sqlite 后端的倒排库路径，默认 ./ngram.db。
	// 与 index.db 分开：倒排是派生数据，删掉只会让 /search 重建，不影响文件索引。
	NgramPath string `mapstructure:"ngramPath"`
}

func initLog() (*zap.SugaredLogger, func()) {
	cleanup, err := logConfig.InitLogger(selfConfig.Log)
	if err != nil {
		// 配置写错也不要让服务起不来：zap 全局此时仍是默认的 no-op logger，
		// 至少保证进程能跑，错误直接打到标准错误。
		fmt.Fprintln(os.Stderr, "日志初始化失败，回退到默认输出:", err)
	}
	return zap.L().Sugar(), cleanup
}

func initConfig() {
	//读取yaml文件
	v := viper.New()
	//设置读取的配置文件名
	//v.SetConfigName("go")
	v.SetConfigFile("go.yaml")
	//windows环境下为%GOPATH，linux环境下为$GOPATH
	//v.AddConfigPath("/Users/yangyue/workspace/go/src/webDemo/")
	//设置配置文件类型
	//v.SetConfigType("yaml")

	v.SetDefault("log.level", "info")
	v.SetDefault("log.filename", "./logs/default.log")
	v.SetDefault("log.maxsize", 100)
	v.SetDefault("log.maxbackups", 3)
	v.SetDefault("log.maxage", 30)
	v.SetDefault("log.isstacktrace", true)
	v.SetDefault("log.isstdout", true)
	v.SetDefault("dumpPath", "./dump")
	v.SetDefault("innerAddr", "127.0.0.1:9103")
	v.SetDefault("watchAttrib", false)
	v.SetDefault("maxDeltaFiles", defaultMaxDeltaFiles)
	v.SetDefault("deltaMergeRatio", 4)
	v.SetDefault("historyEnabled", false)
	v.SetDefault("mountCheckInterval", 60)
	v.SetDefault("historyPath", "./deleted.db")
	v.SetDefault("historyRetentionDays", 30)
	v.SetDefault("ngramBackend", "memory")
	v.SetDefault("ngramPath", "./ngram.db")
	if err := v.ReadInConfig(); err != nil {
		logger.Errorw("err", zap.Error(err))
	}
	//也可以直接反序列化为Struct
	if err := v.Unmarshal(&selfConfig); err != nil {
		logger.Errorw("err", zap.Error(err))
	}
	selfConfig.WALThreshold *= 1024 * 1024
	jwt.SetJwtSecret(selfConfig.JwtSecret)
}

func moveChar(name *string) *string {
	// 使用正则表达式去除两边的符号，只保留字母、数字和其他语言文字
	nameStr := re.ReplaceAllString(*name, "")
	return &nameStr
}

// 自定义 BasicAuth 中间件
func BasicAuthMiddleware() gin.HandlerFunc {
	return func(c *gin.Context) {
		// 获取 Authorization 头部  satoken=VqYmmj3GWjlubAcXsBkoP4KZHtdpFTHIv6NPmcZbRHkzOcbjxnViPxpJMeRb
		authHeader := c.GetHeader("token")
		if authHeader == "" {
			c.AbortWithStatus(http.StatusUnauthorized)
			return
		}

		_, err := jwt.ParseToken(authHeader)
		if err != nil {
			c.AbortWithStatus(http.StatusUnauthorized)
			return
		}
		// 身份验证成功，继续执行后续处理
		c.Next()
	}
}

func login(context *gin.Context) {
	reqBody := getJson(context)
	name := reqBody["name"]
	pwd := reqBody["pwd"].(string)
	if name, ok := name.(string); ok {
		if selfConfig.Account == name && selfConfig.Password == pwd {
			if token, err := jwt.GenerateToken(1); err == nil {
				OkResponse(context, http.StatusOK, "登录成功", token)
			} else {
				OkResponse(context, http.StatusInternalServerError, "登录失败", nil)
			}
		} else {
			OkResponse(context, http.StatusUnauthorized, "用户名或者密码错误", nil)
		}
	} else {
		OkResponse(context, http.StatusBadRequest, "无效的用户名", nil)
	}
}

// 将[]interface{}转换为[]string的方法
func convertToStringSlice(data interface{}) ([]string, error) {
	// 断言类型为[]interface{}
	interfaceSlice, ok := data.([]interface{})
	if !ok {
		return nil, errors.New("数据不是[]interface{}类型")
	}

	// 转换为[]string
	var stringSlice []string
	for _, v := range interfaceSlice {
		str, ok := v.(string)
		if !ok {
			return nil, errors.New("元素不是字符串类型")
		}
		stringSlice = append(stringSlice, str)
	}

	return stringSlice, nil
}

func search(c *gin.Context) {
	var req SearchReq
	if err := c.ShouldBindJSON(&req); err != nil {
		c.JSON(http.StatusBadRequest, gin.H{
			"code": 400,
			"msg":  "参数错误：" + err.Error(),
		})
		return
	}
	// 启动后 N-gram 索引在后台重建，建好之前搜索会返回空结果，
	// 明确告知调用方"稍后重试"比给个假空集更安全
	if !searchReady.Load() {
		SendResponse(c, http.StatusServiceUnavailable, "搜索索引正在构建中，请稍后重试", nil)
		return
	}
	result := fileSystem.Search(req)
	// 记录关键词和命中数：线上要看 /search 的真实使用频率和单次代价，
	// 光靠 TimingMiddleware 只能看到"请求了多少次"，看不到"搜什么、命中多少"。
	logger.Infow("搜索", "关键词", req.Keywords, "命中", result.Total,
		"offset", req.Offset, "limit", req.Limit)
	SendResponse(c, http.StatusOK, "", result)
}

// changed 查询指定目录在时间范围内是否有文件变更
func changed(c *gin.Context) {
	var req ChangeQueryReq
	if err := c.ShouldBindJSON(&req); err != nil {
		SendResponse(c, http.StatusBadRequest, "参数错误："+err.Error(), nil)
		return
	}
	result, err := fileSystem.QueryChange(&req)
	if err != nil {
		var qErr *changeQueryError
		if errors.As(err, &qErr) {
			SendResponse(c, qErr.Status, qErr.Msg, nil)
			return
		}
		logger.Errorw("变更查询失败", zap.Error(err))
		SendResponse(c, http.StatusInternalServerError, err.Error(), nil)
		return
	}
	SendResponse(c, http.StatusOK, "", result)
}

func create(context *gin.Context) {
	reqBody := getJson(context)
	names := reqBody["names"]

	nameSlice, err := convertToStringSlice(names)
	if err != nil {
		OkResponse(context, http.StatusBadRequest, "参数错误："+err.Error(), nil)
		return
	}

	if len(nameSlice) == 0 {
		SendResponse(context, http.StatusBadRequest, "名称列表不能为空", nil)
		return
	}

	mu.Lock()
	defer mu.Unlock()
	successCount := 0
	for _, nameStr := range nameSlice {
		cleanedName := moveChar(&nameStr)
		if cleanedName == nil || *cleanedName == "" {
			logger.Warn("跳过空名称")
			continue
		}
		saveName(*cleanedName)
		successCount++
	}

	SendResponse(context, http.StatusOK, fmt.Sprintf("成功保存 %d 个无效名称", successCount), nil)
}
func saveName(name string) {
	id := atomic.AddUint64(&lastID, 1)
	nOff, nLen := Store.PutName(name)
	node := FileNode{
		ID: id, ParentID: 0,
		Size: 0, ModTime: time.Now().Unix(),
		NameOff: nOff,
		NameLen: nLen,
		PathOff: 0,
		PathLen: 0,
		Invalid: true,
	}
	SetNode(&node)
	indexManager.AddToIndex(name, id)
	searchCache.InvalidateByNewFile(name)
	WriteWALInvalid(&node, name)
}
func openUrl(context *gin.Context) {

	SendResponse(context, http.StatusOK, "", selfConfig.Skip)
}
func exportInvalid(context *gin.Context) {

	var invalidNodes []string
	for _, node := range Nodes {
		if node.Invalid {
			name := Store.Get(node.NameOff, node.NameLen)
			invalidNodes = append(invalidNodes, name)
		}
	}

	jsonData, err := json.MarshalIndent(gin.H{
		"count": len(invalidNodes),
		"names": invalidNodes,
	}, "", "  ")
	if err != nil {
		logger.Errorw("JSON 序列化失败", zap.Error(err))
		SendResponse(context, http.StatusInternalServerError, "导出失败", nil)
		return
	}
	filename := fmt.Sprintf("invalid_nodes_%s.json", time.Now().Format("20060102_150405"))

	context.Header("Content-Description", "File Transfer")
	context.Header("Content-Transfer-Encoding", "binary")
	context.Header("Content-Disposition", fmt.Sprintf("attachment; filename=%s", filename))
	context.Header("Content-Type", "application/json")
	context.Data(http.StatusOK, "application/json", jsonData)
}

func deleteFile(context *gin.Context) {
	reqBody := getJson(context)
	path := reqBody["path"]
	pathStr := path.(string)
	info, err := os.Stat(pathStr)
	if err != nil {
		OkResponse(context, http.StatusInternalServerError, "获取文件信息出错", nil)
		return
	}
	if info.IsDir() {
		err = os.RemoveAll(pathStr)
	} else {
		err = os.Remove(pathStr)
	}
	if err != nil {
		OkResponse(context, http.StatusInternalServerError, "删除错误", err)
		logger.Errorw("", zap.Error(err))
		return
	}
	SendResponse(context, http.StatusOK, "删除成功", err)
}
func deleteInvalid(context *gin.Context) {
	reqBody := getJson(context)
	id := reqBody["id"]
	mu.Lock()
	defer mu.Unlock()
	// 【修复】将 float64 转换为 uint64
	var nodeID uint64
	switch v := id.(type) {
	case float64:
		nodeID = uint64(v)
	case uint64:
		nodeID = v
	default:
		logger.Errorw("无效的 ID 类型", "id", id)
		SendResponse(context, http.StatusBadRequest, "无效的 ID 类型", nil)
		return
	}
	node, exists := Nodes[nodeID]
	if !exists {
		SendResponse(context, http.StatusNotFound, "节点不存在", nil)
		return
	}

	if !node.Invalid {
		SendResponse(context, http.StatusBadRequest, "该节点不是无效节点", nil)
		return
	}
	name := Store.Get(node.NameOff, node.NameLen)

	indexManager.RemoveFromIndex(name, nodeID)

	DeleteNodeFromMap(nodeID)

	searchCache.InvalidateByID(nodeID)
	WriteWALInvalidDelete(&node, name)

	SendResponse(context, http.StatusOK, "删除成功", nil)
}
func TimingMiddleware() gin.HandlerFunc {
	return func(c *gin.Context) {
		start := time.Now()

		c.Next()

		duration := time.Since(start)
		logger.Infow("接口耗时",
			"path", c.Request.URL.Path,
			"method", c.Request.Method,
			"status", c.Writer.Status(),
			"duration", duration.String(),
			"duration_ms", float64(duration.Nanoseconds())/1e6,
		)
	}
}

// startInnerServer 在独立端口上起一个不校验 token 的内部接口服务。
//
// 只暴露目录变更查询，路径与主端口保持一致（/filess/changed），调用方只需换端口；
// 监听地址由 go.yaml 的 innerAddr 决定，默认 127.0.0.1:9103 仅本机可访问。
func startInnerServer(addr string) *http.Server {
	if addr == "" {
		logger.Warn("innerAddr 未配置，跳过内部接口启动")
		return nil
	}

	inner := gin.New()
	inner.Use(gin.Recovery())
	inner.Use(TimingMiddleware())
	inner.POST("/filess/changed", changed)
	inner.POST("/filess/list", listDir)
	inner.POST("/filess/digest", digestDir)
	inner.POST("/filess/history", historyList)
	inner.NoRoute(func(c *gin.Context) {
		c.JSON(http.StatusNotFound, gin.H{"message": "Page not found"})
	})

	srv := &http.Server{Addr: addr, Handler: inner}
	go func() {
		logger.Infof("内部接口（免 token）启动成功: http://%s/filess/changed", addr)
		// 端口被占用等错误只记日志，不影响主端口
		if err := srv.ListenAndServe(); err != nil && !errors.Is(err, http.ErrServerClosed) {
			logger.Errorw("内部接口启动失败", zap.String("addr", addr), zap.Error(err))
		}
	}()
	return srv
}

func main() {
	initConfig()
	var logCleanup func()
	logger, logCleanup = initLog()
	defer logCleanup()  // 退出前关闭日志写入器，停止定时任务
	defer logger.Sync() // 刷新日志缓存

	fileSystem = NewFileSystemIndex()

	// 倒排索引后端：必须在 Start 之前定下来，启动扫描会边入库边写倒排。
	ngramBackend = strings.ToLower(strings.TrimSpace(selfConfig.NgramBackend))
	if ngramBackend == "" {
		ngramBackend = "memory"
	}
	if ngramSQLiteMode() {
		if err := ngramDBOpen(selfConfig.NgramPath); err != nil {
			logger.Errorw("倒排库初始化失败，/search 将不可用", zap.Error(err))
		} else {
			logger.Infof("倒排索引后端: sqlite（%s）", selfConfig.NgramPath)
		}
	} else {
		logger.Infof("倒排索引后端: 内存位图（gram 1..10）")
	}

	fileSystem.Start(selfConfig.Roots, selfConfig.DumpPath)

	// 删除历史库：默认关闭，historyEnabled=true 才建库并记录
	if !selfConfig.HistoryEnabled {
		logger.Infow("删除历史已关闭（historyEnabled=false），不写入任何记录，/filess/history 返回 503")
	} else if err := initHistoryDB(selfConfig.HistoryPath); err != nil {
		logger.Errorw("删除历史库初始化失败，该功能不可用", zap.Error(err))
	} else if historyDB != nil {
		logger.Infof("删除历史库已就绪: %s（保留 %d 天）", selfConfig.HistoryPath, effectiveRetentionDays())
	}

	//创建一个服务
	ginServer := gin.Default()

	// Apply the error handling middleware
	ginServer.Use(ErrorHandlingMiddleware())
	ginServer.Use(TimingMiddleware())

	// 使用 embed.FS 提供静态文件服务
	ginServer.GET("/static/*filepath", func(c *gin.Context) {
		filePath := c.Param("filepath")
		if filePath == "" || filePath == "/" {
			c.Redirect(http.StatusMovedPermanently, "/")
			return
		}

		// 去掉开头的 /
		content, err := staticFiles.ReadFile("static" + filePath)
		if err != nil {
			c.JSON(http.StatusNotFound, gin.H{
				"message": "File not found",
			})
			return
		}

		// 根据文件扩展名设置 Content-Type
		contentType := "application/octet-stream"
		if len(filePath) > 4 {
			ext := filePath[len(filePath)-4:]
			switch ext {
			case ".css":
				contentType = "text/css; charset=utf-8"
			case ".js":
				contentType = "application/javascript; charset=utf-8"
			case ".png":
				contentType = "image/png"
			case ".jpg", ".peg":
				contentType = "image/jpeg"
			case ".gif":
				contentType = "image/gif"
			case ".svg":
				contentType = "image/svg+xml"
			}
		}

		c.Data(http.StatusOK, contentType, content)
	})

	// 根路径返回 index-go.html（不使用模板引擎，直接返回文件内容）
	ginServer.GET("/", func(c *gin.Context) {
		content, err := staticFiles.ReadFile("static/index-go.html")
		if err != nil {
			c.JSON(http.StatusInternalServerError, gin.H{
				"message": "Internal Server Error",
			})
			return
		}
		c.Data(http.StatusOK, "text/html; charset=utf-8", content)
	})
	// 自定义404错误处理
	ginServer.NoRoute(func(c *gin.Context) {
		c.JSON(http.StatusNotFound, gin.H{
			"message": "Page not found",
		})
	})
	files := ginServer.Group("/filess")

	{
		//访问地址，处理我们的请求 Request Response
		files.POST("/login", login)
		files.POST("/search", BasicAuthMiddleware(), search)
		files.POST("/changed", BasicAuthMiddleware(), changed)
		files.POST("/list", BasicAuthMiddleware(), listDir)
		files.POST("/digest", BasicAuthMiddleware(), digestDir)
		files.POST("/history", BasicAuthMiddleware(), historyList)
		files.POST("/create", BasicAuthMiddleware(), create)
		files.POST("/delete", BasicAuthMiddleware(), deleteFile)
		files.POST("/deleteInvalid", BasicAuthMiddleware(), deleteInvalid)
		files.POST("/exportInvalid", BasicAuthMiddleware(), exportInvalid)
		files.GET("/openUrl", BasicAuthMiddleware(), openUrl)
	}
	// 内部服务调用入口：另一个端口、同一路径、不校验 token
	startInnerServer(selfConfig.InnerAddr)
	startPprofDebug()

	logger.Info("9102端口启动成功")
	//服务器端口
	ginServer.Run(":9102") /*默认是8080*/
}
