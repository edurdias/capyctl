# Custom video engine example (`api: videos`)

This directory contains a runnable, zero-dependency Python 3 reference adapter
for Keystone's asynchronous video API ([Video models](../../guide/deploy.md#video-models),
[Video requests](../../guide/requests.md#video-requests)):

- `server.py`: loopback HTTP server implementing `/health`, `/idle`,
  `POST /v1/videos` (JSON and multipart), `GET /v1/videos/{id}`,
  `GET /v1/videos/{id}/content`, and `DELETE /v1/videos/{id}` with per-launch
  Bearer authentication (`VIDEO_API_KEY`).
- `manifest.yaml`: custom-engine manifest declaring `api: videos`,
  `inputs: [text, image, audio]`, `max_concurrent_jobs: 1`, `health: /health`,
  and `idle` JSON reporting.
- `deployment.yaml`: example deployment document using that profile.

## Quick start

1. Make the adapter executable and prepare a model directory under your host's
   models directory (for example `~/models/example/video-demo`):

   ```bash
   chmod +x docs/examples/custom-video-engine/server.py
   mkdir -p ~/models/example/video-demo
   ```

2. Register the custom engine with Keystone:

   ```bash
   keystone engine add --custom "$(pwd)/docs/examples/custom-video-engine/server.py" \
     --name custom-video-demo \
     --manifest docs/examples/custom-video-engine/manifest.yaml \
     --approve-env VIDEO_RENDER_CMD
   ```

3. Deploy and start the model:

   ```bash
   keystone deploy model --file docs/examples/custom-video-engine/deployment.yaml
   keystone start deployment video-demo --wait
   ```

4. Submit a video job, poll until `completed`, download the MP4, and delete the
   staged artifact when done:

   ```bash
   JOB_ID=$(curl -sS http://127.0.0.1:8443/v1/videos \
     -H "Authorization: Bearer $KEY" \
     -H "Content-Type: application/json" \
     -d '{"model":"video-demo","prompt":"A calm ocean at sunrise","duration":2.0}' \
     | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')

   curl -sS "http://127.0.0.1:8443/v1/videos/${JOB_ID}" \
     -H "Authorization: Bearer $KEY"

   curl -sS "http://127.0.0.1:8443/v1/videos/${JOB_ID}/content" \
     -H "Authorization: Bearer $KEY" \
     -o output.mp4

   curl -sS -X DELETE "http://127.0.0.1:8443/v1/videos/${JOB_ID}" \
     -H "Authorization: Bearer $KEY"
   ```

## Wiring a real video generator

By default, `server.py` renders a test MP4 with `ffmpeg` (when installed) or
writes a minimal valid MP4 container so you can verify the Keystone workflow
before connecting a GPU model. To plug in a real local generator (avatar,
image-to-video, or text-to-video), pass `--engine-env VIDEO_RENDER_CMD="..."`
on `keystone deploy model` (or replace `run_job` in your own copy of
`server.py`). Your command receives `VIDEO_MODEL_DIR`, `VIDEO_PROMPT_FILE`,
`VIDEO_DURATION`, optional `VIDEO_IMAGE_FILE` / `VIDEO_AUDIO_FILE`, and must
write the finished MP4 to `VIDEO_OUTPUT_FILE`.
