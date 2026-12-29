# Paraformer ASR：容器与原生两种跑法

`lecture` 插件默认用通义听悟（云端）；`transcriber = "local"` 时走这里的本地
ASR。原先它以 `paraformer-asr` 容器运行，**2026-12-29 起生产改为原生 systemd
进程**（Ru41 自己的容器数归零）。

接口不变（whisper.cpp 兼容）：

- `GET /` 健康检查
- `POST /inference`（multipart 字段 `file`）→ `{"text": "..."}`

## 原生（生产当前用法）

前置：`ffmpeg`、Python ≥3.12（223 上是 3.14），模型目录约 305MB。

```bash
# 1) 模型（从旧容器或发布包取，放到 ~/ru41-asr/models/）
#    model.int8.onnx / punct.int8.onnx / silero_vad.onnx / tokens.txt
mkdir -p ~/ru41-asr/models
docker cp paraformer-asr:/models/. ~/ru41-asr/models/   # 只在还有旧容器时

# 2) Python 依赖
python3 -m venv ~/ru41-asr/venv
~/ru41-asr/venv/bin/pip install -i https://pypi.tuna.tsinghua.edu.cn/simple \
  sherpa-onnx soundfile fastapi "uvicorn[standard]" python-multipart numpy

# 3) 代码与单元
cp deploy/paraformer/server.py ~/ru41-asr/server.py
cp deploy/paraformer/ru41-asr.service ~/.config/systemd/user/ru41-asr.service
systemctl --user daemon-reload
systemctl --user enable --now ru41-asr.service
curl -s http://127.0.0.1:50001/
```

`lecture` 配置：

```toml
[lecture]
transcriber = "local"
asr_api = "whispercpp"
asr_base_url = "http://127.0.0.1:50001"   # 旧值 http://paraformer-asr:50000 只对容器内可解析
```

## 容器（历史）

`Dockerfile` 仍保留：模型不随镜像下载，先在 `models/` 备好再
`docker build -t paraformer-asr .`，容器内监听 50000；旧部署把 50000 映射到宿主
50001。容器形态只在需要回滚时使用。
