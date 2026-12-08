# Diagnóstico e Correções: Câmera Lenta Durante a Gravação no Layout Somente Câmera

> **Escopo e método:** revisão completa de todo o código-fonte do repositório (`src/`, `ui/`, `tests/`, `Cargo.toml`) aliada a **testes empíricos reais** na máquina do projeto (webcam USB real, FFmpeg/DirectShow, encoder de hardware/software, builds Debug e Release, e leitura do `settings.json` ativo). Nenhum código de produção foi modificado; apenas o relatório foi adicionado.

---

## 1. Resumo Executivo e Contexto Medido

### 1.1 Ambiente e configuração real avaliada

| Item | Valor observado na máquina / projeto |
| --- | --- |
| **CPU / GPU** | `AMD Ryzen 5 3600` (6 núcleos / 12 threads) · `AMD Radeon RX 7600` (1920×1080 @ 165 Hz) |
| **Webcam física** | `GENERAL WEBCAM` (`USB\VID_1B3F&PID_2247`), modo selecionado `1280×720 @ 30 fps` com `vcodec=mjpeg` |
| **Exposição / imagem da webcam** | `YAVG ≈ 148,8` (`YMIN = 0`, `YMAX = 247–254`, `SATAVG ≈ 4,4`); `IAMCameraControl` com `Exposure = -4 (Auto, faixa -13..-1)`. A imagem está bem iluminada, porém o driver entrega **~20,0–20,8 fps reais** (`~48 ms/quadro`) enquanto anuncia `30 fps` ao DirectShow |
| **`settings.json` ativo** (`%APPDATA%\DeskRec\settings.json`) | Layout 0 (`Layout padrão`): Tela `G27FC A` (`1920×1080`) @ `60 fps`, `H.265`, `MP4`, áudio `Ambos` (mixado no vídeo), **`drop_frames: false`**, PiP habilitado (`GENERAL WEBCAM`).<br>Layout 1 (`Camera`, ativo): Somente câmera (`GENERAL WEBCAM`), `60 fps` (limitado a `30 fps` quando inicia nele), `H.265`, `MP4`, áudio `Ambos`, **`drop_frames: false`**. |
| **Ambiente ao gravar** | `hide_desktop_icons_on_record: true` (2 exceções: `Este Computador`, `Lixeira`), `hide_taskbar_on_record: true`, `block_notifications_on_record: true`, `floating_widget_on_record: true` |
| **Binários em `target/`** | `target\debug\deskrec.exe` atualizado (`08/12/2026 14:45`, **build sem otimizações `opt-level = 0`**); `target\release\deskrec.exe` **desatualizado** (`07/12/2026 21:21`, anterior ao commit `28de4db`, portanto sem `mjpeg` fixo, sem limite 720p e sem encoder HW). |

### 1.2 Visão geral das causas encontradas

O problema **não é uma única falha**, e sim a soma de **6 fatores** que se agravam especificamente quando o usuário grava usando o layout somente com câmera:

| Prioridade | Causa-raiz | Impacto observado | Onde | Esforço |
| --- | --- | --- | --- | --- |
| **P0** | Acoplamento síncrono da thread de leitura do pipe (`deskrec-camera`) ao `SwitchSink` + `PipelineSink` com `drop_frames = false` + `-rtbufsize 64M` FIFO | Na troca **Tela (1080p60) → Câmera (720p)** ou quando o encoder atrasa, a leitura da webcam trava/atrasa; o `dshow` acumula dezenas de segundos em fila FIFO e o `PipelineSink` carimba quadros velhos com `started.elapsed()`, gerando **vídeo em câmera lenta (~0,45× em Debug)** e atraso crescente | `src/camera/mod.rs:238,300-335`<br>`src/overlay.rs:114-135`<br>`src/pipeline/mod.rs:140-152` | Médio |
| **P0** | `resample_bgra` realiza ~2,07 milhões de divisões 64-bit/frame dentro do `Mutex` do `SwitchSink` | Na troca **Tela (1080p) → Câmera (720p)**, `push` salta de **3–7 µs** (PiP) para **10,35 ms** em Release (3.451× mais lento) e **103,4 ms** em Debug (`9,4 fps`, 14.774× mais lento) | `src/capture/mod.rs:178-249`<br>`src/ui/mod.rs:564,2655-2663` | Baixo |
| **P0** | Sondagem de encoder de hardware (`MAX_HW_PROBE_LATENCY = 450 ms`) rejeita `AMF` sob contenção de startup e fixa `Software` (`libx265`) para sempre | `h264_amf`/`hevc_amf` já levam ~316–319 ms ociosos; em paralelo com `camera_scan` no startup subiram para **523 ms** e foram rejeitados. Em `1080p60`, `libx265 superfast` rende só **30 fps (`0,503x`)** e trava a câmera via `drop_frames = false` | `src/encoder/ffmpeg.rs:34,132-199`<br>`src/ui/mod.rs:156-161,271-273` | Baixo |
| **P1** | Relógio do pipeline (`started`) nasce antes do trabalho de shell, da parada do preview e da reabertura da câmera; driver `dshow` com timestamps falsos de `30 fps` vs `~20,5 fps` reais | **Congelamento inicial de ~1,03 s** no início da gravação somente câmera; sem `-use_wallclock_as_timestamps 1`, `dshow` acumula `diff` crescente e o pipeline duplica ~33% (30 fps) ou ~66% (60 fps) dos quadros em cadência irregular | `src/ui/mod.rs:470-621,2540-2607`<br>`src/pipeline/mod.rs:331,381-407`<br>`src/camera/mod.rs:236-270` | Médio |
| **P1** | `PreviewTap::MIN_INTERVAL = 33 ms`, falta de pausa no preview quando oculto durante gravação, e ausência de GOP (`-g`) no MP4 fragmentado | `MIN_INTERVAL = 33 ms` descarta quadros de 30 fps com jitter (caindo para ~15 fps no preview); `PreviewTap` continua convertendo BGRA→RGBA com a janela minimizada/na bandeja durante gravação; `hevc_amf` gera só 1 keyframe em 5 s | `src/preview.rs:27,120-140`<br>`src/ui/mod.rs:371-382,2161`<br>`src/encoder/ffmpeg.rs:59-130,281` | Baixo |
| **P2** | Alocação em `OverlaySink::push`, varredura de ícones no `explorer.exe` a cada 500 ms e tráfego BGRA (4 B/px) em vez de YUV (`1,5` B/px) | Sobrecarga contínua de CPU/IPC durante a gravação e conversão dupla `yuvj420p → BGRA → yuv420p` (pipe em YUV420p/NV12 é **1,59×–2,44×** mais rápido) | `src/overlay.rs:294-300`<br>`src/shell/windows.rs:891-947`<br>`src/camera/mod.rs:270` | Baixo / Médio |

---

## 2. Por que Ocorre Somente no Layout Só com Câmera e Somente Durante a Gravação

A arquitetura atual trata a mesma `CameraSession` de formas radicalmente diferentes dependendo de onde os frames são consumidos:

| Cenário | Caminho real do frame na thread `deskrec-camera` | O que acontece na prática |
| --- | --- | --- |
| **1. Preview só câmera (fora da gravação)**<br>`src/ui/mod.rs:3142-3184` | `CameraTap` (`forward=true`) → `PreviewTap(None)` (`downscale` 1280×720 → 480×270) | **Rápido:** não passa por `SwitchSink`, não faz `resample_bgra` para 1080p, não passa por `PipelineSink` e não há processo encoder competindo nem bloqueando com `drop_frames = false`. |
| **2. Gravação Tela + Câmera (PiP)**<br>`src/ui/mod.rs:2553-2599`<br>`src/overlay.rs:114-135` | `CameraTap` (`forward=false`) → `CameraSlot::publish` (troca ponteiro `Arc`) | **Instantâneo (3–7 µs/frame):** a thread da câmera **nunca** chama `SwitchSink`, **nunca** chama `PipelineSink`, **nunca** bloqueia no encoder. A thread da tela (`WindowsCapturer`) já está em `1920×1080` (zero `resample_bgra`) e apenas cola a miniatura PiP (`blit_bgra` 422×237 px ≈ `0,05 ms` em Release / `3,18 ms` em Debug). Se a tela atrasar, a câmera apenas sobrescreve `CameraSlot` com o último frame. |
| **3. Gravação iniciada em Tela (1080p60) e trocada ao vivo para layout só Câmera**<br>`src/ui/mod.rs:2655-2663`<br>`src/capture/mod.rs:178-220` | `CameraTap` (`forward=true`) → `SwitchSink::push` → **`resample_bgra(1280×720 → 1920×1080)`** → `OverlaySink::push` → `PreviewTap::push` (720p→1080p→270p) → **`PipelineSink::push_frame` (`tx.send()` bloqueante)** | **Gargalo máximo:** o `SwitchSink` tem geometria fixa do início da gravação (`1920×1080 @ 60 fps`, `fast_preset = false`). A thread `deskrec-camera` passa a executar em série: (a) `resample_bgra` em 2,07M pixels por quadro, (b) `downscale` para preview, (c) envio ao canal do encoder onde `tx.send()` **bloqueia** a leitura do pipe se o encoder estiver abaixo de 60 fps em 1080p. |
| **4. Gravação iniciada diretamente no layout só Câmera (720p30)**<br>`src/ui/mod.rs:436-667,2601-2607` | `CameraTap` (`forward=true`) → `SwitchSink` (sem resample) → `OverlaySink` → `PreviewTap` → `PipelineSink::push_frame` (`tx.send()` bloqueante) | **Congelamento + sensível ao encoder/drop_frames:** o relógio `pipeline_started` começa antes das operações de shell e da reabertura da webcam (**>1 s congelado** no início); qualquer atraso no encoder ou no `PreviewTap` bloqueia a leitura do `stdout` do ffmpeg de captura, acumulando frames velhos no `-rtbufsize 64M`. Além disso, `target\debug\deskrec.exe` (`08/12`) ou `target\release\deskrec.exe` (`07/12`, pré-`28de4db`) agravam o sintoma. |

Diagrama comparativo do caminho da thread `deskrec-camera`:

```text
[PiP em Tela+Câmera — nunca bloqueia]
dshow ─▶ ffmpeg #1 ─▶ stdout ─▶ deskrec-camera ─▶ CameraSlot::publish (3-7 µs) ──(FIM)

[Somente Câmera durante gravação — caminho síncrono e bloqueante]
dshow (rtbuf 64M FIFO) ─▶ ffmpeg #1 (MJPEG→BGRA) ─▶ stdout (read_exact sem BufReader)
  ─▶ deskrec-camera ─▶ CameraTap ─▶ SwitchSink (Mutex + resample_bgra 720p→1080p)
  ─▶ OverlaySink (RwLock + clone String) ─▶ PreviewTap (downscale BGRA→RGBA)
  ─▶ PipelineSink (frame.pts = started.elapsed() - 60ms; tx.send() BLOQUEIA se drop_frames=false)
  ─▶ deskrec-encoder ─▶ ffmpeg #2 (BGRA→yuv420p + libx265/hevc_amf)
```

---

## 3. Evidências Empíricas dos Testes Realizados

Todos os números abaixo foram medidos diretamente nesta máquina contra a webcam `GENERAL WEBCAM` e os arquivos compilados do repositório.

### 3.1 Teste 1 — Troca ao vivo `Tela (1080p60) + PiP` → `Somente Câmera` (H.265, MP4, `drop_frames = false`)

Reprodução exata da sequência `start_screen_capture` + `CameraTap::routed` → `capturer.stop()` + `forward.store(true)` de `src/ui/mod.rs:2655-2663`:

| Build | Fase | FPS real lido da câmera (`cam_in`) | Tempo médio de `push()` | Tempo máx. de `push()` | Intervalo entre frames (`p50` / `p90` / `max`) |
| --- | --- | --- | --- | --- | --- |
| **Debug** (`opt-level=0`, igual `target\debug\deskrec.exe`) | Fase 1: Tela + PiP (3 s) | `19,0 fps` (57 frames) | **`7 µs`** | `19 µs` | `max = 67 ms` |
| **Debug** (`opt-level=0`) | Fase 2: Somente Câmera (5 s) | **`9,4 fps`** (47 frames) | **`103.417 µs` (103,4 ms)** | `109.257 µs` | `p50 = 107 ms`, `p90 = 109 ms`, `max = 111 ms` |
| **Release** (`opt-level=3`, `lto=thin`) | Fase 1: Tela + PiP (3 s) | `18,7 fps` (56 frames) | **`3 µs`** | `6 µs` | `max = 64 ms` |
| **Release** (`opt-level=3`, `lto=thin`) | Fase 2: Somente Câmera (5 s) | `20,6 fps` (103 frames) | **`10.353 µs` (10,35 ms)** | `10.641 µs` | `p50 = 48 ms`, `p90 = 48 ms`, `max = 64 ms` |

**Benchmark isolado das rotinas de pixel em CPU:**

| Função | Debug (`opt-level=0`) | Release (`opt-level=3`, dimensões em runtime / `black_box`) |
| --- | --- | --- |
| `resample_bgra(1280×720 → 1920×1080)` | **`65,30 ms/frame`** | `10,35 ms/frame` no `SwitchSink` (dimensões dinâmicas = 2.073.600 divisões `divq` por frame; com constantes de compilação cai para `1,037 ms`) |
| `downscale_bgra_to_rgba(1920×1080 → 480×270)` | `2,44 ms/frame` | `0,134 ms/frame` |
| `blit_bgra` (PiP `422×237` em `1080p`) | `3,18 ms/frame` | `0,054 ms/frame` |

**Conclusão do Teste 1:**
- Em **Debug**, apenas `resample_bgra` + `downscale` + bloqueio consumiram **`103,4 ms` por frame**, reduzindo a leitura da câmera de **20 fps para 9,4 fps** (`-53%`).
- Mesmo em **Release**, o custo de `push()` na thread da câmera sobe **3.451×** (`3 µs` → `10,35 ms`) ao entrar no modo somente câmera após troca de layout.

### 3.2 Teste 2 — Mecanismo do efeito "câmera lenta" literal (`-rtbufsize 64M` FIFO + `started.elapsed()`)

1. No log `-loglevel verbose` da `GENERAL WEBCAM` em `1280×720` MJPEG, cada pacote comprimido tem **~56–66 KB** (`size 65856`).
2. `src/camera/mod.rs:238` configura `-rtbufsize 64M` no `dshow`. Como o buffer fica antes da decodificação MJPEG, **64 MiB comportam ~985 pacotes MJPEG (~33 a 49 segundos de vídeo!)** em fila FIFO.
3. Quando a thread `deskrec-camera` lê mais devagar que a webcam captura (por ex. a `9,4 fps` em Debug, ou bloqueada em `tx.send()` com `drop_frames = false` quando o encoder cai abaixo da taxa da câmera):
   - O `ffmpeg` de captura **não descarta** os quadros velhos; continua enfileirando no buffer circular de 64 MiB e entrega todos em sequência atrasada pelo pipe.
   - Ao sair do pipe (segundos depois), `PipelineSink::push_frame` (`src/pipeline/mod.rs:140`) sobrescreve o timestamp com `frame.pts = self.started.elapsed().saturating_sub(frame.latency)`.
   - **Resultado:** cada 1 segundo de movimento real na webcam leva ~2,2 segundos para escoar pelo `read_exact`, recebendo PTS de relógio de parede distribuído ao longo de ~2,2 segundos. **O arquivo final reproduz o movimento em câmera lenta real (~0,45×)**, acumulando ~0,55 s de atraso adicional por segundo em relação ao áudio (que continua no tempo real).

### 3.3 Teste 3 — Contenção na sondagem de encoder de hardware (`probe_hardware_encoder`)

`src/ui/mod.rs:156-161` dispara `encoder::warm_up_hardware_encoders()` no startup **ao mesmo tempo** que `camera_scan.start()` (`src/ui/mod.rs:271-273`, que executa `ffmpeg -list_devices` + `ffmpeg -list_options` por dispositivo). Em `src/encoder/ffmpeg.rs:34`, o limite rígido é `MAX_HW_PROBE_LATENCY = 450 ms`:

| Condição do teste | `h264_nvenc` / `hevc_nvenc` | `h264_qsv` / `hevc_qsv` | `h264_amf` | `hevc_amf` |
| --- | --- | --- | --- | --- |
| **Máquina ociosa** | Falha (`81 ms` / `71 ms`) | Falha (`172 ms` / `172 ms`) | `316 ms` (`exit=0`, aceito; faixa 5x: `314–332 ms`) | `319 ms` (`exit=0`, aceito; faixa 5x: `309–322 ms`) |
| **Em paralelo com `camera::devices()` (simulando startup)** | Falha (`93 ms` / `82 ms`) | Falha (`200 ms` / `207 ms`) | **`523 ms` (`exit=0`) → REJEITADO (`> 450 ms`)!** | `326 ms` (`exit=0`, aceito) |

Quando `h264_amf` ou `hevc_amf` ultrapassa `450 ms` uma única vez na inicialização, `H264_ENCODER` / `H265_ENCODER` (`OnceLock`, `src/encoder/ffmpeg.rs:44-45,188`) grava **`HardwareEncoder::Software` permanentemente** para toda a sessão (e o aviso sai apenas em `log::debug!`, invisível no filtro padrão `"info"`).

**Impacto do fallback para software nas configurações do usuário (`1920×1080 @ 60 fps`, `H.265`, `drop_frames = false`):**

| Encoder testado (5 s de BGRA sintético → MP4) | FPS de codificação | Velocidade relativa (`speed`) | Com `drop_frames = false` |
| --- | --- | --- | --- |
| `hevc_amf` (`1280×720 @ 30`) | `> 300 fps` | `10,1x` | Acompanha com folga |
| `libx265 -preset ultrafast` (`1280×720 @ 30`) | `101 fps` | `3,32x` | Acompanha em CPU |
| `hevc_amf` (`1920×1080 @ 60`) | `248 fps` | `4,11x` | Acompanha com folga |
| **`libx265 -preset superfast` (`1920×1080 @ 60`)** | **`30 fps`** | **`0,503x` (metade do tempo real!)** | **Satura fila em 12 frames (~0,2 s), bloqueia `tx.send()` → trava a câmera e gera câmera lenta** |

Além disso, caso uma webcam não anuncie modo `1280×720` e caia em `640×480`, `resolve_encoder` (`src/encoder/ffmpeg.rs:177-182`) **força software** porque exige `MIN_HW_WIDTH = 1280` e `MIN_HW_HEIGHT = 720` — embora a própria sondagem na linha 149 já teste os encoders HW em `256×144`.

### 3.4 Teste 4 — Congelamento inicial de ~1,03 s na gravação iniciada no modo somente câmera

No teste E2E `cam720` (`1280×720 @ 30`, `H.265`, `MP4`, `fast_preset = true`, `drop_frames = false`) simulando `600 ms` de atraso entre `pipeline::start` e o primeiro quadro (custo real de `hide_except` + `hide_taskbar` + `block_notifications` + `preview_stopped.recv()` + abertura do `dshow`):
- `camera::start` sozinho levou **`277,5 ms`**;
- o filtro `freezedetect` no arquivo MP4 gerado acusou **congelamento de `1,033 s`** logo no início (`freeze_start: 0.0333333` → `freeze_end: 1.066667`);
- total de frames escritos = `211` em `7,03 s` (incluindo os frames duplicados no início), com áudio muxado válido (`6,80 s`).

**Por que isso acontece:** `pipeline::start` (`src/ui/mod.rs:470`) fixa `started = Instant::now()` **antes** de ocultar ícones/barra/notificações na thread da UI (linhas 489–545), **antes** de `preview_stopped.recv()` esperar o encerramento do `ffmpeg` de preview (linha 2541) e **antes** de abrir o novo processo `ffmpeg` da câmera (linha 2603). Em `src/pipeline/mod.rs:381-407`, o primeiro frame que chega (~0,9–1,2 s após `started`) é gravado sozinho (`last` vazio); quando o segundo frame chega, `fill` vale ~30 quadros e o encoder escreve ~29 cópias idênticas do quadro 0 em rajada.

### 3.5 Teste 5 — Comportamento físico da webcam `GENERAL WEBCAM` e desvio do `dshow`

Verificações diretas na webcam real:
- **Luminância/exposição:** `signalstats` = `YAVG: 148.8`, `YMIN: 0`, `YMAX: 247–254`, `SATAVG: 4.35–4.54`; `IAMCameraControl` = `Exposure: -4 (Auto)`. Descarta escurecimento extremo como causa.
- **Taxa real de captura em todos os modos:**
  - `mjpeg 1280×720 @ 30`: **`20,0 fps`** (`p10=47 ms`, `p50=48 ms`, `p90=48 ms`, `max=64 ms`)
  - `mjpeg 1920×1080 @ 30`: **`20,0 fps`** (`120 frames em 5,92 s`)
  - `mjpeg 640×480 @ 30`: **`20,0 fps`** (`120 frames em 5,92 s`)
  - `yuyv422 640×480 @ 30`: **`20,0 fps`** (`120 frames em 5,91 s`)
  - `mjpeg 1280×720` sem `-framerate`: **`20,0 fps`** (`90 frames em 4,45 s`)
- **Anomalia de timestamp do driver DirectShow:** o driver informa intervalo de `33,33 ms` (`30 fps`) nos pacotes enquanto entrega 1 frame a cada `~48 ms`. No log `-loglevel verbose`, o `diff` entre timestamp do `dshow` e relógio de parede (`graph timestamp`) cresce **`+14,66 ms` por quadro** (atingindo `+3,97 s` após apenas 4 segundos nominais). Quando `-t 6` rodou sem `-use_wallclock_as_timestamps 1`, levou **`9,74 s` de relógio** para gerar `180` frames. Com `-use_wallclock_as_timestamps 1`, `3,09 s` reais geraram `62` frames (`speed = 0,981x`).
- **Efeito no vídeo:** no DeskRec, o `PipelineSink` usa o relógio real (`self.started.elapsed()`), então o vídeo não estica para 9,74 s quando a leitura acompanha os 20,5 fps. Porém, encaixar 20,5 fps dentro de uma linha do tempo fixa de **30 fps** gera padrão de repetição desigual (`2-1-2-1`, ~33% de quadros duplicados) e, a **60 fps** (layout `Camera` do usuário quando trocado a partir da Tela), gera **~66% de quadros duplicados**, dando sensação de engasgo em movimento contínuo.

### 3.6 Teste 6 — Largura de banda no pipe (`BGRA` vs `NV12`/`YUV420p`) e keyframes no MP4

Benchmark de 2 processos `ffmpeg` em pipe (`testsrc2` → pipe `rawvideo` → `hevc_amf`):

| Resolução / FPS | `bgra` (atual) | `nv12` | `yuv420p` | Ganho (`bgra` → `yuv420p`) |
| --- | --- | --- | --- | --- |
| `1280×720 @ 30` (5 s) | `944 ms` (`6,21x`, 540 MB) | `654 ms` (`9,54x`, 202,5 MB) | **`592 ms` (`10,7x`, 202,5 MB)** | **1,59× mais rápido** e 2,67× menos bytes |
| `1920×1080 @ 60` (5 s) | `3.143 ms` (`1,67x`, 2,43 GB) | `1.490 ms` (`3,67x`, 911 MB) | **`1.287 ms` (`4,33x`, 911 MB)** | **2,44× mais rápido** e 2,67× menos bytes |

Além disso, ao inspecionar o MP4 fragmentado gerado por `hevc_amf` durante 5 s (150 frames): **`ffprobe -skip_frame nokey` retornou apenas 1 keyframe (`0.000000`)**. Sem `-g` explícito em `encoder_args`, o `hevc_amf` usa GOP longo padrão (~250+ frames), prejudicando a fragmentação `+frag_keyframe` e o seek.

### 3.7 Teste 7 — Estado atual do portão de qualidade

| Comando | Resultado |
| --- | --- |
| `cargo fmt --check` | Limpo em todos os arquivos do projeto |
| `cargo clippy --lib --bins --tests -- -D warnings` | **Passou** (`0` avisos/erros) |
| `cargo test --lib` | **Passou** (`63 passed; 0 failed; 3 ignored`) |

---

## 4. Demais Pontos Encontrados na Revisão do Projeto

1. **`PreviewTap::MIN_INTERVAL = 33 ms` corta FPS do preview ao vivo (`src/preview.rs:27`):** com webcam a 30 fps (`33,33 ms` nominais) ou jitter entre `31–32 ms`, `now.duration_since(previous) < 33ms` rejeita 1 em cada 2 quadros, derrubando a pré-visualização para **15 fps** na UI (no teste de `20,5 fps`, o intervalo de 48 ms passou direto; o corte ocorre quando a câmera opera perto de 30 fps).
2. **Preview continua processando com janela minimizada ou na bandeja durante gravação (`src/ui/mod.rs:371-382, 2161`):** em `hide_main_window` (`if !ui.get_recording()`), quando o usuário grava e oculta a janela principal para a bandeja (ou a minimiza), o `PreviewTap` continua rodando `downscale_bgra_to_rgba` e o timer `preview_tick` continua executando `snapshot()` (clone de `Vec<u8>`) + `to_slint_image()` (outra cópia) a cada 33 ms sem necessidade.
3. **Alocação por quadro no `OverlaySink::push` (`src/overlay.rs:294-300`):** mesmo quando a sobreposição está desativada (caso do layout somente câmera), o `OverlaySink` clona `CameraOverlay` — que possui `camera: Option<String>` — **em todo quadro** antes de testar `config.enabled`.
4. **Watcher de ícones faz IPC pesado no `explorer.exe` a cada 500 ms (`src/ui/mod.rs:178`, `src/shell/mod.rs:413-454`, `src/shell/windows.rs:891-947`):** com `visible_desktop_icons` não vazio (`["Este Computador", "Lixeira"]` no `settings.json`), `enforce_hidden` chama `read_desktop_icons` a cada `500 ms`, abrindo o processo do Explorer (`OpenProcess` + `VirtualAllocEx`) e enviando 2 mensagens síncronas por ícone da área de trabalho durante toda a gravação.
5. **Inconsistência de `CameraSession` reaberta ao iniciar gravação (`src/ui/mod.rs:480, 2541, 2601-2607`):** mesmo quando o preview já estava exibindo a mesma webcam na resolução exata, `on_start_clicked` fecha a `CameraSession` do preview (`stop_async`) e abre outra do zero (`camera::start`).
6. **`Drop` de `SwitchSink` / ordem de limpeza em `ui/mod.rs`:** durante a troca ao vivo de `Screen → Camera`, o `SwitchSink` trava a gravação na resolução inicial da tela (`1920×1080`) e faz upscaling por CPU na câmera em todo quadro; além disso, o botão de `fast_preset` só é ativado quando a gravação **começa** em `RecordingTarget::Camera` (`src/ui/mod.rs:468`), não ajudando quando o usuário começa na tela e troca para câmera (ou usa `60 fps` com `drop_frames = false`).

---

## 5. Correções Necessárias (Priorizadas e Detalhadas)

Todas as propostas respeitam as regras de `.agent/rules/rules.md`: **sem novas dependências no `Cargo.toml`**, isolamento Win32 apenas em módulos de plataforma, canais limitados (`bounded`), zero `unwrap()`/`expect()` em produção e UI sem I/O bloqueante.

### P0.1 — Desacoplar leitura do pipe da câmera do encoding e adotar semântica "último quadro"

- **Arquivos:** `src/camera/mod.rs:235-335`, `src/overlay.rs:67-136`, `src/capture/mod.rs:178-220`
- **Problema:** `deskrec-camera` lê o `stdout` sem `BufReader` e empurra diretamente por toda a cadeia síncrona até `tx.send()` do `PipelineSink`. Com `drop_frames = false` ou `resample_bgra` lento, a leitura trava, o `dshow` enche `-rtbufsize 64M` e reproduz segundos de quadros atrasados em câmera lenta.
- **Correção:**
  1. Envolver `stdout` em `std::io::BufReader::with_capacity(1 << 20, stdout)` em `src/camera/mod.rs:283` para reduzir chamadas de sistema ao ler frames BGRA de 3,6–8,3 MB.
  2. Mudar a arquitetura de entrega da `CameraSession` compartilhada para o mesmo modelo **desacoplado** que `WindowsCapturer` já usa (`WindowsHandler::store` + `Pacer` em `src/capture/windows.rs:244-341`):
     - A thread `deskrec-camera` **nunca** executa `resample_bgra`, **nunca** executa `downscale_bgra_to_rgba` e **nunca** bloqueia em `tx.send()`. Ela apenas lê do pipe e publica o quadro mais novo no `CameraSlot` (ou em um slot atômico/canal de tamanho 1 substituindo o frame anterior não consumido), sempre drenando o pipe em tempo real.
     - Uma thread emissora dedicada (ativa apenas enquanto `forward_to_main == true`) lê o frame mais recente do slot na cadência da sessão (`fps`) e o envia ao `SwitchSink` → `OverlaySink` → `PreviewTap` → `PipelineSink`.
     - **Efeito:** mesmo com `drop_frames = false` ativo ou CPU sobrecarregada, a webcam **nunca acumula atraso FIFO** — ela sempre entrega o quadro real mais recente do momento, eliminando 100% o efeito câmera lenta progressivo e a dessincronia com o áudio.
  3. Em `src/camera/mod.rs:236-238`:
     - Passar `-use_wallclock_as_timestamps 1` antes de `-f dshow` (ou reduzir `-rtbufsize` para `"8M"` quando `CameraFormat::VideoCodec("mjpeg")` e `"24M"` para formatos não comprimidos), impedindo dezenas de segundos de buffer acumulado dentro do `ffmpeg` de captura.
     - Tratar na remoção do `-vf fps=...` que, sem `fps=` forçado e com timestamps de relógio, o próprio `Pacer`/pipeline cuida da duplicação exata para o FPS da sessão sem stall do DirectShow.

### P0.2 — Otimizar `resample_bgra` e remover contenção do `Mutex` no `SwitchSink`

- **Arquivos:** `src/capture/mod.rs:137-249`, `src/overlay.rs:202-241`, `src/preview.rs:192-224`
- **Problema:** `resample_bgra` faz `y * src_h / dst_h` e `x * src_w / dst_w` dentro do loop interno (2.073.600 divisões de 64 bits por frame em 1080p!) e copia 4 bytes por `copy_from_slice`. Em Debug leva `65,3 ms/frame`; em Release com dimensões dinâmicas leva `10,35 ms/frame`. O mesmo padrão ocorre em `blit_bgra` e `downscale_bgra_to_rgba`.
- **Correção:**
  1. Pré-computar `x_map` uma única vez por chamada (ou guardar em cache no `SwitchSink` quando `(src_w, src_h)` não mudar):
     ```rust
     // Pré-computa mapeamento de colunas (dst_w iterações em vez de dst_w * dst_h divisões)
     let x_map: Vec<usize> = (0..dst_w as usize)
         .map(|x| (x * src_w as usize / dst_w as usize) * 4)
         .collect();
     ```
  2. Reaproveitar linhas idênticas no upscaling (`720p → 1080p` repete `1/3` das linhas!): se `sy == prev_sy`, copiar a linha já reamostrada no próprio `dst` (`copy_within`) via `memcpy` vetorizado em vez de recalcular pixel a pixel.
  3. Para linhas novas, iterar sobre blocos de 4 bytes (`chunks_exact_mut(4)` / `[u8; 4]`) lendo de `src_row` usando `x_map`, eliminando checagens de bounds repetidas por canal.
  4. Fazer o mesmo pré-cálculo de `x_map` em `blit_bgra` (`src/overlay.rs:230-240`) e `downscale_bgra_to_rgba` (`src/preview.rs:209-223`).
  5. Avaliar tornar `FrameSink: Send + Sync` (todos os sinks já usam `Mutex`/`Atomic`/`RwLock` internamente) para remover o `Mutex<Box<dyn FrameSink>>` de `SwitchSink` (`src/capture/mod.rs:138`), evitando prender o lock durante um eventual `tx.send()` bloqueante.

### P0.3 — Corrigir detecção de encoder de hardware (`probe_hardware_encoder`)

- **Arquivos:** `src/encoder/ffmpeg.rs:30-35, 132-199`, `src/ui/mod.rs:156-161, 271-273`
- **Problema:** `MAX_HW_PROBE_LATENCY = 450 ms` é muito próximo da latência normal a frio do AMF (`~316–332 ms` nesta máquina) e **falha sob contenção de startup** (`523 ms` medidos durante `camera::devices()`), travando o `OnceLock` em `Software` por toda a execução. Além disso, `MIN_HW_WIDTH = 1280` / `MIN_HW_HEIGHT = 720` bloqueia HW para webcams `640×480` ou janelas menores.
- **Correção:**
  1. Elevar `MAX_HW_PROBE_LATENCY` para `Duration::from_millis(1500)` (ou `2000 ms`) e registrar em **`log::warn!`** (não `log::debug!`) caso algum encoder seja descartado por lentidão.
  2. Se a inicialização falhar pelo teto de latência na primeira tentativa sob carga, não gravar `Software` em definitivo sem uma nova verificação fora do pico de startup — ou serializar o `warm_up_hardware_encoders` para rodar após o `camera_scan` (sem 4 processos `ffmpeg` competindo no segundo 0).
  3. Reduzir `MIN_HW_WIDTH` / `MIN_HW_HEIGHT` para `256` × `144` (mesmo tamanho já validado no `probe_hardware_encoder`, `src/encoder/ffmpeg.rs:149`), ou testar a resolução mínima real documentada (`320×240`).
  4. Usar `fast_preset = true` (`ultrafast`) também quando `drop_frames == false` em software ou quando houver transição provável para câmera em layouts salvos, evitando que um fallback para `libx265` a `1080p60` derrube a taxa para `0,50x`.

### P1.1 — Eliminar o congelamento inicial (~1 s) ao gravar no modo somente câmera

- **Arquivos:** `src/ui/mod.rs:470-621, 2530-2608`, `src/pipeline/mod.rs:331, 356-407`
- **Problema:** `pipeline::start` inicia `started = Instant::now()` antes de ocultar ícones, barra de tarefas e notificações na thread da UI, antes do `preview_stopped.recv()` e antes de `camera::start` entregar o primeiro frame. Isso gera ~1 segundo de frames repetidos no início do vídeo (`1,033 s` detectados pelo `freezedetect`).
- **Correção:**
  1. Executar preparação do ambiente (`hide_except`, `hide_taskbar`, `block_notifications`) **fora da thread da UI** (na thread de captura ou thread dedicada antes do sinal de início) — atendendo também à regra *"Thread da UI sagrada"* (`.agent/rules/rules.md` §3).
  2. **Reaproveitar a `CameraSession` do preview** quando o usuário clicar em *Iniciar gravação* com a mesma câmera já aberta no `PreviewRunner`: em vez de parar e reiniciar o processo `ffmpeg` (`PreviewClient::stop_async` + `camera::start`), transferir a sessão/handle ou trocar apenas o sink de destino do `CameraSlot`/roteador. Isso reduz o atraso de abertura de `~300–800 ms` para **`~0 ms`**.
  3. Ancorar o início efetivo do áudio (`AudioRequest.session_start`) e o marco zero do vídeo no instante em que a fonte inicial é realmente iniciada/entregue (ou alinhar o primeiro `frame.pts` se `written == 0`), evitando despejar ~30 quadros congelados no quadro 1 antes do movimento real começar.

### P1.2 — Ajustar `PreviewTap`, pausar conversão quando oculto e reduzir cópias na UI

- **Arquivos:** `src/preview.rs:27, 70-81, 120-140`, `src/ui/mod.rs:371-382, 2150-2166`
- **Problema:** `MIN_INTERVAL = 33 ms` descarta quadros próximos de 30 fps por jitter (`31–32 ms` → preview cai para ~15 fps), e `PreviewTap`/`preview_tick` continuam convertendo e clonando buffers BGRA→RGBA quando a janela principal está oculta na bandeja ou minimizada durante a gravação.
- **Correção:**
  1. Ajustar `MIN_INTERVAL` em `src/preview.rs:27` para `Duration::from_millis(25)` (ou `28 ms`), permitindo que todo quadro de uma webcam de 30 fps atualize o preview sem descartar por jitter de 1–2 ms.
  2. Compartilhar um `Arc<AtomicBool>` (`preview_visible`) entre `ui` e `PreviewTap`: quando a janela principal estiver minimizada ou oculta (`hide_main_window` / `is_minimized()`), o `PreviewTap::tap` retorna imediatamente sem rodar `downscale_bgra_to_rgba`, e `preview_tick` não chama `snapshot()` / `to_slint_image()`.
  3. Opcionalmente, manter um `SharedPixelBuffer` ou escrever diretamente para eliminar a alocação extra de `slot.rgba.clone()` em `PreviewBuffer::snapshot()`.

### P1.3 — Definir intervalo explícito de keyframes (`-g`) para MP4 fragmentado

- **Arquivos:** `src/encoder/ffmpeg.rs:59-130, 257-285`
- **Problema:** Com `hevc_amf` e `+frag_keyframe`, foram observados apenas **1 keyframe em 5 s (150 frames)**. Sem keyframes periódicos, fragmentos MP4 ficam gigantes (perdendo resiliência em queda de energia) e o seek em players fica travado.
- **Correção:** incluir `"-g"` com valor `(spec.fps * 2).to_string()` (1 keyframe a cada 2 segundos, ex.: `60` para 30 fps e `120` para 60 fps) na linha de comando do `FfmpegWriter::spawn` (`src/encoder/ffmpeg.rs:263`).

### P2.1 — Eliminar conversão dupla `YUV → BGRA → YUV` no pipe da câmera (e ganho de 1,6×–2,4×)

- **Arquivos:** `src/camera/mod.rs:270`, `src/encoder/mod.rs:16-34`, `src/encoder/ffmpeg.rs:259`, `src/pipeline/mod.rs`
- **Problema:** A webcam já entrega MJPEG (`yuvj420p`) ou `nv12`/`yuyv422`, mas o `ffmpeg #1` converte para `bgra` (4 B/px) em CPU (`swscaler`), envia por pipe, e o `ffmpeg #2` converte novamente de `bgra` para `yuv420p` (`1,5` B/px). Em 1080p60 isso custa **2,44× mais tempo** (`3,14 s` vs `1,29 s` para 5 s).
- **Correção:** Após aplicar P0.1–P0.3, avaliar adicionar `PixelFormat::Nv12` ou `PixelFormat::Yuv420p` para gravações que começam em modo somente câmera (ou suportar conversão leve no `CameraSlot` apenas para o preview `480×270`), reduzindo em **62,5%** o tráfego de memória e pipes por frame. *(Implementar somente se P0.1–P0.3 não bastarem em hardware mais modesto, pois exige atenção caso o usuário troque ao vivo para Tela BGRA na mesma sessão.)*

### P2.2 — Micro-otimizações em `OverlaySink` e no watcher de ícones (`explorer.exe`)

- **Arquivos:** `src/overlay.rs:294-300`, `src/shell/windows.rs:891-947`, `src/shell/mod.rs:413-454`
- **Correções:**
  1. Em `OverlaySink::push` (`src/overlay.rs:294-300`), checar `enabled` antes de clonar `CameraOverlay`:
     ```rust
     let overlay = {
         let guard = self.config.read().ok();
         match guard.as_deref() {
             Some(cfg) if cfg.enabled => Some(cfg.clone()),
             _ => None,
         }
     };
     ```
     Isso evita alocar/clonar `Option<String>` a cada frame quando o PiP está desligado.
  2. Em `enforce_hidden` (`src/shell/windows.rs:927-941`), antes de chamar `read_desktop_icons` (`OpenProcess` + `VirtualAllocEx` + loop `LVM_GETITEMTEXTW`/`LVM_GETITEMRECT` no `explorer.exe`), checar primeiro `has_window_region(handles.list_view) && is_window_visible(handles.list_view)` junto com `LVM_GETITEMCOUNT` em cache (ou aumentar o intervalo do watcher de `500 ms` para `2000 ms`), evitando IPC cross-process desnecessário duas vezes por segundo durante toda a gravação.

### P2.3 — Observações operacionais sobre Build (`Debug` vs `Release`), `drop_frames = false` e Webcam física

1. **Binário de Release desatualizado:** `target\release\deskrec.exe` estava compilado de `07/12/2026` (sem o commit `28de4db`), enquanto `target\debug\deskrec.exe` (`08/12/2026 14:45`) roda sem otimizações (`opt-level = 0`), amplificando `resample_bgra` de `1–10 ms` para `65,3 ms` (`9,4 fps`). **Após aplicar as correções, sempre gerar e testar com `cargo build --release` / `cargo run --release`** (e opcionalmente avaliar `[profile.dev] opt-level = 1` ou `[profile.dev.package."*"] opt-level = 3` no `Cargo.toml` caso rode em debug durante desenvolvimento).
2. **Impacto de `drop_frames = false` no `settings.json`:** o arquivo do usuário está configurado com `"drop_frames": false` nos dois layouts. Enquanto P0.1 não for implementado, essa opção bloqueia a leitura do pipe da câmera quando o encoder atrasa e amplifica o efeito câmera lenta. Após P0.1, `drop_frames = false` continua seguro para o encoder sem travar a webcam.
3. **Cadência real de `~20,5 fps` da `GENERAL WEBCAM`:** por hardware/exposição automática (`Exposure = -4`), essa webcam entrega ~20,5 fps em qualquer modo (`480p`, `720p`, `1080p`, `MJPEG` ou `YUYV`). Em 30 fps há ~33% de repetição de quadros; em 60 fps (layout `Camera` após troca da Tela) há ~66%. O uso de P0.1 garante movimento em **velocidade real 1,0×** e sincronia perfeita com o áudio dentro dessa cadência máxima do sensor (para obter 30 fps reais nessa câmera seria necessário aumentar a iluminação ambiente ou ajustar exposição manual fora do escopo do app).

---

## 6. Ordem Sugerida de Implementação e Critérios de Validação

Seguindo `.agent/rules/rules.md` §5 (alterar um módulo/responsabilidade por vez):

| Etapa | Módulos afetados | Itens | Critério de aceitação / Testes |
| --- | --- | --- | --- |
| **1** | `src/encoder/ffmpeg.rs`, `src/ui/mod.rs` (warmup) | **P0.3** + **P1.3** | Aumentar `MAX_HW_PROBE_LATENCY`, serializar warmup pós-scan, reduzir `MIN_HW_WIDTH`/`MIN_HW_HEIGHT`, adicionar `-g`. Teste unitário simulando probe lento não fixando software quando HW funciona; `ffprobe` mostrando keyframes periódicos a cada 2 s. |
| **2** | `src/capture/mod.rs`, `src/overlay.rs`, `src/preview.rs` | **P0.2** + **P1.2** + **P2.2a** | `resample_bgra` e `blit_bgra` com `x_map` + cópia de linhas repetidas; `PreviewTap` com `MIN_INTERVAL = 25 ms` e pausa quando oculto; `OverlaySink` sem clone quando desativado. Benchmark: `resample_bgra(720p→1080p)` `< 2 ms` em Release e `< 10 ms` em Debug. |
| **3** | `src/camera/mod.rs`, `src/overlay.rs` | **P0.1** | `BufReader` no `stdout`; `-use_wallclock_as_timestamps 1` e `-rtbufsize` ajustado; thread `deskrec-camera` nunca bloqueia no `PipelineSink` (modelo último quadro + emissor). Teste unitário garantindo que sink bloqueado/lento não trava leitor nem acumula quadros antigos. |
| **4** | `src/ui/mod.rs`, `src/pipeline/mod.rs`, `src/shell/windows.rs` | **P1.1** + **P2.2b** | Mover ocultação de ícones/barra/notificações para fora da thread da UI e antes da âncora da sessão (ou reaproveitar sessão de câmera do preview); reduzir IPC do `enforce_hidden`. Teste E2E sem congelamento `> 100 ms` no início e duração/cadência `1,0×` com `drop_frames = false`. |
| **5** | `src/camera/mod.rs`, `src/encoder/*` *(opcional)* | **P2.1** | Avaliar pipe `yuv420p`/`nv12` direto se ainda houver gargalo em CPUs mais fracas. |

**Portão obrigatório após cada etapa:**
```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo check
cargo test
cargo build --release
```
