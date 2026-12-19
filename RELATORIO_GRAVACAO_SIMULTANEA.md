# Relatório Técnico: Por que a Gravação Simultânea (Horizontal + Vertical) Trava e Como Otimizar Sem Perda de Qualidade

**Projeto:** DeskRec `v0.13.0`  
**Escopo:** Auditoria estática completa do fluxo `RecordingOrientation::Both` (`capture` → `DualSink` → `OverlaySink` / `VerticalSink` → `PreviewTap` → `pipeline` → `FfmpegWriter` → `segmentation` / `face_tracker`) e mapeamento de alternativas sem perda de qualidade.  
**Ambiente consultado (somente leitura):**
- **CPU:** AMD Ryzen 5 3600 (6 núcleos físicos / 12 threads lógicas)
- **GPU:** AMD Radeon RX 7600 (driver `32.0.32031.5009` — `h264_amf` / `hevc_amf` presentes)
- **RAM:** ~32 GB
- **FFmpeg instalado:** `N-129398-gbfce5ca571-20261129` (suporta `libx264`, `libx265`, `h264_amf`, `hevc_amf`, `h264_nvenc`, `hevc_nvenc`, `h264_qsv`, `hevc_qsv`, `scale_d3d11`, `vpp_amf`, `scale_d3d12`, `scale_cuda`, `scale_qsv`, `scale_vulkan`, `split`, `sendcmd`, `zmq`)

> **Escopo desta entrega:** Nenhum arquivo de código (`.rs`, `.slint` ou `Cargo.toml`) foi alterado. Este documento diagnostica todas as causas de travamento/engasgo, compara alternativas arquiteturais que preservam 100% da qualidade visual e descreve exatamente **onde** e **como** aplicar cada otimização.

---

## 1. Resumo Executivo

A gravação simultânea **Horizontal + Vertical (9:16)** trava mesmo em computadores potentes (Ryzen 5 3600 + RX 7600 + 32 GB RAM) por uma **combinação estrutural de contenção de lock, excesso brutal de cópias em RAM/pipe, escala bilinear escalar na CPU e dupla sessão de encoding não ajustada**:

1. **Bloqueio do WGC pelo `Pacer` (`callback.lock()`):** Em [windows.rs](file:///d:/DeskRec/src/capture/windows.rs#L620-L629), o `Pacer` segura o lock do handler da captura durante toda a execução de `DualSink::push_screen` → cópia de `8,3 MB` → `OverlaySink` → `PreviewTap` → `PipelineSink`. Em `WindowSession` ([windows.rs](file:///d:/DeskRec/src/capture/windows.rs#L1045-L1051)), ocorre o mesmo com `shared.lock()`. Com `drop_frames = false`, qualquer lentidão no worker vertical bloqueia `tx.send()` ([vertical.rs](file:///d:/DeskRec/src/vertical.rs#L1508)) e **congela captura, vídeo horizontal, vídeo vertical e preview ao mesmo tempo**.
2. **Orçamento extremo de cópias em RAM e escrita crua em pipe `BGRA`:** Em `1920×1080` (`7,91 MiB` por quadro BGRA), o modo simultâneo movimenta **centenas de MB/s até ~1 GB/s** só em `memcpy` + `WriteFile` de pipe Windows + **dupla conversão `swscale` `BGRA → YUV420p` em CPU**, mesmo quando a tela está 100% parada.
3. **Escala bilinear 1080×1920 em CPU single-thread e sem cache de quadro repetido:** [crop_scale_bilinear_bgra_rect](file:///d:/DeskRec/src/vertical.rs#L506-L638) processa `2.073.600` pixels por quadro em uma única thread escalar (até `124 milhões px/s` em 60 fps), recalculando `x_table` e relendo a mesma linha `sy0`/`sy1` de `1,8×` a `3,6×` (em zoom 2×), inclusive em quadros repetidos enviados pelo `Pacer` quando nada mudou na tela.
4. **Duas sessões FFmpeg independentes e subotimizadas:**
   - Em **hardware AMD (`h264_amf`)** ([ffmpeg.rs](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L98-L118)), o app usa `-pix_fmt yuv420p` (obrigando conversão extra `YUV420p → NV12` porque o hardware trabalha em `nv12`), não define `-usage` e deixa `-async_depth` no padrão **`16`** (até **32 quadros em voo** somando H + V disputando o mesmo motor VCN da GPU).
   - Em **software (`libx264`/`libx265`)** ([ui/mod.rs](file:///d:/DeskRec/src/ui/mod.rs#L798-L812)), o modo simultâneo força `fast_preset = true` (`ultrafast`, **piorando qualidade e dobrando tamanho do arquivo**!) e não limita `-threads`, fazendo 2 instâncias `libx264` abrirem ~`36` threads disputando `12` threads lógicas (*thrashing* de CPU e cache L3).
5. **Efeito bola de neve no `write_repeated`:** Em [pipeline/mod.rs](file:///d:/DeskRec/src/pipeline/mod.rs#L444-L505), após qualquer atraso ou descarte, `max_fill = fps * 2` permite despejar até `60` (30 fps) ou `120` (60 fps) cópias brutas de `7,91 MiB` (**475–949 MiB**) de uma vez pelo pipe `BufWriter(1 MiB)`, agravando o travamento.

> **Conclusão principal:** É possível eliminar os travamentos **sem nenhuma perda de qualidade visual** (inclusive **melhorando** a qualidade quando em software por deixar de forçar `ultrafast`!). Só com a **Onda 1 + Onda 2 (100% Rust puro, zero novas dependências no `Cargo.toml`)**, o tráfego de cópia/pipe cai **62%–95%**, a contenção de lock do WGC desaparece e a escala vertical fica **3×–6× mais rápida**. Caso queira desempenho nível OBS Studio (próximo de 0% de CPU para captura/escala/cor), a **Onda 3 (D3D11/HLSL na GPU)** resolve o problema na raiz.

---

## 2. Fluxo Atual e Onde Estão os Gargalos

```mermaid
flowchart LR
    WGC["WGC D3D11 (VRAM)"] -->|"Download + despadding\n8,3 MB"| HANDLER["WindowsHandler\nstore -> last (8,3 MB)"]
    HANDLER -->|"callback.lock() RETIDO!\nemit_last -> 8,3 MB"| DUAL["DualSink\ndispatch_vertical"]

    DUAL -->|"copia 8,3 MB\n(ou send bloqueante!)"| VQ["bounded(2)\ndeskrec-vertical-worker"]
    DUAL -->|"zero-copy"| HSW["SwitchSink -> OverlaySink\n(aloca x_map todo frame)"]
    HSW --> HPREV["PreviewTap 16:9\n(MIN_INTERVAL 25ms)"]
    HPREV --> HPIPE["Pipeline H\nwrite_repeated (max 2s)"]
    HPIPE --> HFF["FFmpeg #1\nBufWriter 1 MiB\nBGRA -> YUV420p/NV12"]

    VQ --> VSINK["VerticalSink\n2,07M px bilinear 1T\n(recalcula mesmo parado)"]
    VSINK --> VPREV["PreviewTap 9:16\n(MIN_INTERVAL 25ms)"]
    VPREV --> VPIPE["Pipeline V\nwrite_repeated (max 2s)"]
    VPIPE --> VFF["FFmpeg #2\nBufWriter 1 MiB\nBGRA -> YUV420p/NV12"]

    CAM["Webcam (FFmpeg dshow)"] --> MATTE["MatteSink (ONNX #1)"]
    MATTE --> SLOT["CameraSlot (sem generation)"]
    SLOT --> HSW
    SLOT --> VSINK
    VSINK -.->|"se CaptureSource::Camera"| FACE["AsyncFaceTracker (ONNX #2!)"]
```

### Orçamento aproximado de bytes por segundo (`1920×1080` H + `1080×1920` V, `BGRA 32 bpp`)

Um único quadro `1920×1080` (ou `1080×1920`) em BGRA ocupa:

`1920 × 1080 × 4 = 8.294.400 bytes` (`7,91 MiB`)

| Etapa (por quadro em 1080p) | 30 fps | 60 fps | Observação |
|---|---:|---:|---|
| WGC `as_nopadding_buffer` + `store` → `last` | `475 MiB/s` | `949 MiB/s` | 2 cópias quando o monitor atualiza |
| `WindowsHandler::emit_last` (`last` → `buf`) | `237 MiB/s` | `475 MiB/s` | **Ocorre mesmo com tela parada** |
| `DualSink::dispatch_vertical` (`copy_from_slice`) | `237 MiB/s` | `475 MiB/s` | **Ocorre mesmo com tela parada e sem PiP** |
| Escrita `stdin` FFmpeg #1 + #2 (`rawvideo BGRA`) | `475 MiB/s` | `949 MiB/s` | Passa por `BufWriter(1 MiB)` + pipe síncrono |
| Leituras + `swscale` `BGRA → YUV420p` nos 2 FFmpeg | `475 MiB/s` (in) | `949 MiB/s` (in) | Convertido **duas vezes** em CPU |
| **Total mínimo em RAM/pipe (fora encoders)** | **~1,9 GiB/s** | **~3,8 GiB/s** | **Em NV12 sem cópias repetidas cai para ~0,3–0,6 GiB/s** |

*Memória parada só de buffers crus `1080p` (`7,91 MiB` cada):* `WindowsHandler` (`2`) + `VerticalSink::source_pool` (até `4`) + `DualSink::fallback_pool` (até `2`) + fila `bounded(2)` (`2`) + `Pipeline H` (até `6` fila + `last`) + `Pipeline V` (até `6` fila + `last`) ≈ **`~180–200 MiB`**, pressionando constantemente o cache L3 (32 MB no Ryzen 5 3600).

---

## 3. Catálogo Priorizado de Causas Raiz (Arquivo e Linha Exatos)

### Prioridade P0 — Causam travamento direto na gravação simultânea

#### P0-1. `Pacer` retém lock da captura durante todo o `sink.push()` + risco de bloqueio total com `drop_frames = false`
- **Onde:**
  - [src/capture/windows.rs#L592-L629](file:///d:/DeskRec/src/capture/windows.rs#L592-L629) (`WindowsHandler::emit_last` e `spawn_pacer`)
  - [src/capture/windows.rs#L1045-L1051](file:///d:/DeskRec/src/capture/windows.rs#L1045-L1051) (`run_window_pacer`)
  - [src/vertical.rs#L1459-L1524](file:///d:/DeskRec/src/vertical.rs#L1459-L1524) (`DualSink::dispatch_vertical`)
- **Causa:**
  - Em `spawn_pacer`, `let mut handler = callback.lock(); handler.tick();` segura o lock do handler WGC enquanto executa: cópia de `7,91 MiB` no `DualSink` + `OverlaySink::blit_bgra_rounded` + `PreviewTap::tap` (`downscale_bgra_to_rgba`) + `PipelineSink::push_frame`.
  - Durante esse tempo, `on_frame_arrived` do WGC não consegue atualizar `self.last`.
  - Com `drop_frames = false`, `DualSink::dispatch_vertical` executa `tx.send(job)` **bloqueante** (linha 1508), e `PipelineSink::push_frame` também bloqueia em `tx.send(frame)` ([pipeline/mod.rs#L222](file:///d:/DeskRec/src/pipeline/mod.rs#L222)). Basta o worker vertical atrasar por alguns frames para **congelar simultaneamente captura, horizontal, vertical e preview**.

#### P0-2. Tráfego massivo de `rawvideo BGRA` nos 2 pipes + dupla conversão `BGRA → YUV420p` em CPU
- **Onde:**
  - [src/encoder/ffmpeg.rs#L28](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L28) (`STDIN_BUFFER = 1 << 20`)
  - [src/encoder/ffmpeg.rs#L276-L309](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L276-L309) (`-pixel_format bgra`)
  - [src/ui/mod.rs#L788-L812](file:///d:/DeskRec/src/ui/mod.rs#L788-L812) (`PixelFormat::Bgra8` em ambos os pipelines)
- **Causa:**
  - O formato final gravado **já é 4:2:0 (`yuv420p` ou `nv12`)** em todos os encoders ([ffmpeg.rs#L78](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L78), [L95](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L95), [L116](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L116), [L127](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L127)).
  - Mesmo assim, enviamos `32 bpp` (`7,91 MiB`/quadro) por **dois** pipes com `BufWriter` de apenas `1 MiB` (menor que 1/7 de frame!) para o FFmpeg converter `BGRA → YUV420p` **duas vezes** em CPU.
  - Em `1080p60` simultâneo, são **`949 MiB/s`** atravessando pipes anônimos do Windows (buffer padrão do SO ~4–64 KB).

#### P0-3. `crop_scale_bilinear_bgra_rect` escalar, single-thread, redundante em telas paradas e sem cache de linhas horizontais
- **Onde:** [src/vertical.rs#L506-L638](file:///d:/DeskRec/src/vertical.rs#L506-L638), [L1098-L1118](file:///d:/DeskRec/src/vertical.rs#L1098-L1118), [L1205-L1225](file:///d:/DeskRec/src/vertical.rs#L1205-L1225)
- **Causa:**
  - Em `1080×1920`, processa `2.073.600` pixels por frame numa única thread (`deskrec-vertical-worker`) sem SIMD explícito nem paralelismo por faixas.
  - Como `crop` vertical faz **upscaling** vertical (`1080 → 1920` = `1,78×`; com zoom `200%`: `540 → 1920` = `3,56×`), o loop atual relê `px0[sx0]`, `px0[sx1]`, `px1[sx0]`, `px1[sx1]` e refaz toda a interpolação horizontal **~2× a ~3,6× repetidas** para as mesmas linhas `sy0`/`sy1`.
  - Recalcula `x_table` em toda chamada ([vertical.rs#L545-L557](file:///d:/DeskRec/src/vertical.rs#L545-L557)) — no modo dividido com câmera, **2 vezes por frame** (uma para tela, outra para câmera), destruindo o cache do vetor.
  - **Reprocessa todos os 2 milhões de pixels mesmo quando o frame da tela e o `crop` não mudaram** (em telas paradas emitidas pelo `Pacer`).

#### P0-4. Configuração subótima dos encoders (AMF sem `nv12`/`async_depth`, software forçando `ultrafast` e sem limite de threads)
- **Onde:**
  - [src/encoder/ffmpeg.rs#L59-L130](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L59-L130) (`encoder_args`)
  - [src/ui/mod.rs#L798](file:///d:/DeskRec/src/ui/mod.rs#L798) e [L811](file:///d:/DeskRec/src/ui/mod.rs#L811) (`fast_preset = true`)
- **Causa:**
  - **`h264_amf` / `hevc_amf` (GPU desta máquina):** usa `-pix_fmt yuv420p` (linha 116) em vez de `nv12` (formato nativo do AMF, forçando conversão extra `YUV420p → NV12`), não define `-usage` e deixa `-async_depth` no default **`16`** (`32` quadros pendentes somando H + V no mesmo motor VCN da RX 7600).
  - **`libx264` / `libx265` (fallback software):** `fast_preset = true` força **`ultrafast`** (degradando qualidade e inflando bitrate/I/O de disco — **contraria o requisito "sem perda de qualidade"**) e **não passa `-threads`**, fazendo 2 encoders disputarem os mesmos núcleos com `~18` threads cada (`~36` threads em 12 lógicas).
  - **Resolução pequena `< 640×360`:** uma janela pequena gravada em `Ambos` faz o horizontal cair em software ([ffmpeg.rs#L30-L31](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L30-L31)) enquanto o vertical roda em hardware.

#### P0-5. Rajadas de `write_repeated` após qualquer engasgo (`max_fill = fps * 2`)
- **Onde:** [src/pipeline/mod.rs#L444](file:///d:/DeskRec/src/pipeline/mod.rs#L444), [L454-L505](file:///d:/DeskRec/src/pipeline/mod.rs#L454-L505)
- **Causa:**
  - Como `rawvideo` por pipe não tem timestamp, após um atraso de `0,5 s`–`2 s` o `due_frames` manda `write_repeated` empurrar até **`60`–`120` quadros inteiros** de uma vez (`475–949 MiB` em rajada síncrona no `stdin`!), travando a thread do encoder, esgotando o pipe e ampliando o engasgo.

---

### Prioridade P1 — Agravam fortemente travamentos e desperdício de CPU/RAM

#### P1-1. `DualSink` sempre copia `7,91 MiB` mesmo sem PiP horizontal + `fallback_pool` quase ocioso
- **Onde:** [src/vertical.rs#L1372](file:///d:/DeskRec/src/vertical.rs#L1372), [L1442-L1457](file:///d:/DeskRec/src/vertical.rs#L1442-L1457), [L1485-L1513](file:///d:/DeskRec/src/vertical.rs#L1485-L1513)
- **Causa:**
  - O frame é copiado apenas para evitar que `OverlaySink` horizontal suje o buffer antes do vertical ler. Mesmo quando `overlay.enabled == false`, copia **`7,91 MiB`** em todo quadro (`237–475 MiB/s`).
  - `fallback_pool` só recebe buffer quando `try_send` falha *depois* de alocar/adquirir; quase sempre cai em `sink.acquire()`, disputando `source_pool`.

#### P1-2. `std::thread::sleep(interval)` sem precisão de 1 ms nem deadline cumulativo no `Pacer`
- **Onde:** [src/capture/windows.rs#L644-L656](file:///d:/DeskRec/src/capture/windows.rs#L644-L656) e [L996](file:///d:/DeskRec/src/capture/windows.rs#L996)
- **Causa:** No Windows, o timer padrão tem granularidade de ~`15,6 ms`. `sleep(16.6 ms)` ou `sleep(33.3 ms)` vira facilmente `31 ms` / `47 ms`, gerando jitter contínuo e fazendo `due_frames` alternar `fill = 0` e `fill = 2` (engasgos regulares nos dois vídeos gravados).

#### P1-3. Câmera no modo dividido é reescalada 60×/s mesmo entregando 20–30 fps
- **Onde:** [src/vertical.rs#L1159-L1177](file:///d:/DeskRec/src/vertical.rs#L1159-L1177) e [src/overlay.rs#L29-L64](file:///d:/DeskRec/src/overlay.rs#L29-L64)
- **Causa:** Ao contrário da imagem estática (que já tem `cached_split_band` em [vertical.rs#L1121-L1156](file:///d:/DeskRec/src/vertical.rs#L1121-L1156)), o `CameraSlot` não guarda `generation: u64`. Por isso o `VerticalSink` reescala o quadro da webcam (`1280×720` → `1080×672`) em **todo frame da tela** (até 60×/s), repetindo trabalho idêntico em 50%–67% dos frames.

#### P1-4. Dupla inferência ONNX quando remoção de fundo + câmera principal vertical estão ativas
- **Onde:** [src/vertical.rs#L1267-L1268](file:///d:/DeskRec/src/vertical.rs#L1267-L1268) e [src/face_tracker.rs#L61-L109](file:///d:/DeskRec/src/face_tracker.rs#L61-L109)
- **Causa:** Quando o usuário grava `Ambos` em um layout **somente câmera** com **remoção/desfoque de fundo** ligado:
  - `MatteSink` roda `selfie_segmenter_square/landscape.onnx` na CPU.
  - `VerticalSink::push_camera_main` dispara `AsyncFaceTracker`, que roda **um segundo `selfie_segmenter_landscape.onnx` idêntico** sobre o mesmo quadro da câmera!
- **Além disso:** no modo `Ambos` com tela dividida usando **câmera**, `pip_max_size_for_overlay` ([ui/mod.rs#L3170](file:///d:/DeskRec/src/ui/mod.rs#L3170)) retorna `None`, forçando o `MatteSink` a processar `720p`/`1080p` inteiro concorrendo com os 2 encoders.

#### P1-5. `PreviewTap` dentro do caminho crítico do WGC + taxa acima da UI
- **Onde:** [src/preview.rs#L31](file:///d:/DeskRec/src/preview.rs#L31) (`MIN_INTERVAL = 25 ms`), [src/ui/mod.rs#L71](file:///d:/DeskRec/src/ui/mod.rs#L71) (`PREVIEW_TICK = 33 ms`), [src/ui/mod.rs#L846-L862](file:///d:/DeskRec/src/ui/mod.rs#L846-L862)
- **Causa:** `PreviewTap` converte/escala quadros até **40×/s** (`25 ms`), enquanto a UI só lê a cada **`33 ms`** (30×/s) — **25% do trabalho é descartado**. E no ramo horizontal, isso ocorre **enquanto o `callback.lock()` do WGC está retido**.

---

### Prioridade P2 — Otimizações complementares de polimento

#### P2-1. `OverlaySink::blit_bgra_rounded` aloca `x_map: Vec<usize>` em todo frame
- **Onde:** [src/overlay.rs#L420-L422](file:///d:/DeskRec/src/overlay.rs#L420-L422)
- *(Nota: `blend_pixel_alpha` já usa `div_255` sem instrução `DIV` em [overlay.rs#L318](file:///d:/DeskRec/src/overlay.rs#L318); o ponto pendente é cachear `x_map` e pular `src[3] == 0` mais cedo).*

#### P2-2. `WindowsCursorTracker` chama múltiplas APIs Win32/DWM por quadro em captura de janela
- **Onde:** [src/capture/windows.rs#L1175-L1192](file:///d:/DeskRec/src/capture/windows.rs#L1175-L1192)
- Chama `IsWindow`, `IsWindowVisible`, `IsIconic`, `DwmGetWindowAttribute(DWMWA_CLOAKED)` e `DwmGetWindowAttribute(DWMWA_EXTENDED_FRAME_BOUNDS)` até 60×/s. Cachear o retângulo por `~33–50 ms` (ou invalidar quando o cursor se mover) corta IPC DWM desnecessário.

#### P2-3. `Mutex` desnecessário em `DualSink::vertical_tx` e `RwLock` lidos por quadro
- **Onde:** [src/vertical.rs#L1371](file:///d:/DeskRec/src/vertical.rs#L1371) e [L1465-L1478](file:///d:/DeskRec/src/vertical.rs#L1465-L1478)
- `vertical_tx` só é zerado no `Drop::drop(&mut self)`, que já possui acesso exclusivo — guardar `Sender` direto (ou `UnsafeCell`? Não, basta `Arc` ou `Option` em um wrapper sem lock no hot path usando `AtomicBool` de fechamento).

#### P2-4. Avaliação de desempenho sempre em `release`
- Embora [Cargo.toml#L55-L56](file:///d:/DeskRec/Cargo.toml#L55-L56) já use `opt-level = 2` em `dev`, o binário `target/debug/deskrec.exe` não tem `lto = "thin"` nem `opt-level = 3`. Sempre validar fluidez da gravação simultânea com `cargo run --release` / `target/release/deskrec.exe`.

---

## 4. Comparativo de Alternativas (Sem Perda de Qualidade)

| Abordagem | Novas deps no `Cargo.toml`? | Perda de qualidade? | Ganho estimado | Complexidade / Risco | Quando escolher |
|---|---|---|---|---|---|
| **A. Onda 1 — Desacoplar locks, zero-copy `Arc`, dedup de frame parado, cache de câmera, `AMF nv12`/`async_depth`, `PreviewTap` 33 ms** | **Não** | **Nenhuma** (e melhora software se tirar `ultrafast`) | **Muito alto** (elimina travamentos em tela parada e bloqueios WGC; corta ~50%–80% das cópias) | Baixa / Baixo | **Imediatamente** (primeira implementação) |
| **B. Onda 2 — Bilinear separável 2-passadas + SIMD/faixas + `NV12` no pipe (1× conversão) + reuso de máscara ONNX** | **Não** | **Nenhuma** (4:2:0 idêntico ao encoder; ≤ 1 px no UV par do crop) | **Altíssimo** (pipe **−62,5%**, bilinear **3×–6× mais rápido**, 2ª rede ONNX **−100%**) | Média / Baixo–Médio | **Logo em seguida** (ideal para 1080p60 liso em CPU/GPU) |
| **C. FFmpeg único com `-filter_complex` + `split` (+ `sendcmd`/`zmq` para crop dinâmico)** | **Não** | **Nenhuma** | Alto para crop estático (1 pipe, 1 `swscale` ou `scale_d3d11`/`vpp_amf`); moderado para crop dinâmico | Média / Médio (gerenciar IPC `zmq`/named pipe para mover crop sem lag no Windows) | Alternativa excelente se quiser **1 único processo FFmpeg** quando enquadramento é fixo ou usando `zmq` |
| **D. Onda 3 — GPU Zero-Copy nativo (`ID3D11Texture2D` → HLSL / `ID3D11VideoProcessor` → NV12/encoder)** | **Sim** (features D3D11 / `windows` ou bindings de encoder; requer aprovação conforme `rules.md`) | **Nenhuma** (bilinear/bicúbico de GPU em `< 0,1 ms`) | **Máximo (nível OBS Studio)** — quase 0% CPU em captura/escala/cor mesmo em 1080p60/1440p60 | Alta / Médio–Alto | Melhor solução definitiva para jogos/alto FPS e notebooks modestos |

### Análise técnica honesta sobre a Alternativa C (FFmpeg único + `split` + `zmq`)
- O FFmpeg instalado (`N-129398`) **possui** `split`, `sendcmd`, `zmq`, `scale_d3d11`, `vpp_amf`, `scale_vulkan` e `overlay_vulkan`.
- **Onde brilha:** gravação **estática** (ex.: tela centralizada ou câmera fixa sem seguir cursor/rosto) → 1 único pipe, `split`, `crop`/`scale` em C/SIMD ou GPU (`vpp_amf`/`scale_d3d11`), 2 saídas simultâneas em 1 comando FFmpeg.
- **Onde é delicado:** no modo dinâmico (seguir cursor/rosto a 30–60 fps), enviar `crop x/y` via `zmq` ou `sendcmd` adiciona complexidade de socket/IPC por quadro, dessincronia entre posição do cursor e frame específico no buffer do filtro e dificuldade de compor imagem estática/PiP arredondado dinâmico. Por isso, **para seguir cursor/rosto**, **A + B (Rust puro)** ou **D (D3D11/HLSL)** é muito mais confiável e preciso.

---

## 5. Como Aplicar Cada Otimização (Guia Detalhado)

### Onda 1 — Correções Cirúrgicas de Alto Impacto (Zero Deps, Baixo Risco)

#### 1.1 Soltar `callback.lock()` e `shared.lock()` antes de chamar `sink.push()`
- **Arquivo:** [src/capture/windows.rs](file:///d:/DeskRec/src/capture/windows.rs#L592-L629) e [L704-L718](file:///d:/DeskRec/src/capture/windows.rs#L704-L718)
- **Como aplicar:**
  - Guardar `sink: Arc<dyn FrameSink>` fora do `Mutex` de `WindowsHandler`/`WindowShared` (em `spawn_pacer`, clonar o `Arc<dyn FrameSink>` antes de entrar no loop).
  - Dentro de `callback.lock()` / `shared.lock()`, apenas ler o ponteiro `Arc<Vec<u8>>` do último quadro e o `pts` (`< 1 µs`), **soltar o lock imediatamente**, e só então chamar `sink.push(frame)`.
  - Trocar `std::thread::sleep(interval)` ([windows.rs#L648](file:///d:/DeskRec/src/capture/windows.rs#L648)) por **deadline acumulativo** + timer de alta resolução do Windows (`CreateWaitableTimerExW` com `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`, via `windows-sys` sem nova dependência):

```rust
// Em Pacer::spawn:
let mut next_tick = Instant::now() + interval;
while !flag.load(Ordering::Relaxed) {
    let now = Instant::now();
    if next_tick > now {
        high_res_sleep(next_tick - now); // CreateWaitableTimerExW
    }
    if flag.load(Ordering::Relaxed) { break; }
    tick();
    next_tick += interval;
    if next_tick + interval < Instant::now() {
        // Evita rajada de compensação após suspensão/stall longo.
        next_tick = Instant::now() + interval;
    }
}
```

#### 1.2 Compartilhar quadros com `Arc<Vec<u8>>` + `frame_id: u64` (Zero-copy real e skip em tela parada!)
- **Arquivos:** [src/capture/mod.rs](file:///d:/DeskRec/src/capture/mod.rs#L85-L93), [src/capture/windows.rs](file:///d:/DeskRec/src/capture/windows.rs#L571-L606), [src/vertical.rs](file:///d:/DeskRec/src/vertical.rs#L1459-L1524), [src/overlay.rs](file:///d:/DeskRec/src/overlay.rs#L555-L589)
- **Como aplicar:**
  - Adicionar `generation: u64` (incrementado apenas em `store()` quando um quadro **novo** chega do WGC!) em `WindowsHandler` e `Frame`.
  - No `DualSink`, compartilhar o buffer de origem entre os dois ramos sem `copy_from_slice` de `7,91 MiB` usando `Arc<Vec<u8>>` (ou `SharedFrame`).
  - No `OverlaySink` horizontal:
    - Se `overlay.enabled == false` (nenhum PiP): **0 bytes copiados!**
    - Se `overlay.enabled == true`: antes de desenhar o PiP, **ou** desenha numa cópia reciclada **apenas se** o `Arc` ainda estiver compartilhado (`Arc::strong_count > 1`), **ou** (melhor!) mantém um pequeno backup do retângulo do PiP (`422×237×4 ≈ 400 KB`, **20× menor** que `7,91 MiB`) ou compõe o PiP somente numa etapa exclusiva do horizontal.
  - **Resultado imediato:** em gravação sem PiP horizontal, o custo do `DualSink` cai de **`237–475 MiB/s` → `0 MiB/s`**. Em tela parada, o `Pacer` não precisa nem copiar `self.last`.

#### 1.3 Deduplicação inteligente e cache de webcam no `VerticalSink`
- **Arquivos:** [src/overlay.rs#L29-L64](file:///d:/DeskRec/src/overlay.rs#L29-L64) (`CameraSlot`), [src/vertical.rs#L1042-L1253](file:///d:/DeskRec/src/vertical.rs#L1042-L1253)
- **Como aplicar:**
  1. **Cache do quadro vertical inteiro:** guardar em `VerticalState` uma chave `LastRenderKey { frame_gen, src_w, src_h, crop_bits, pip_style, cam_gen, split_img_gen, overlay_hash }`. Se for igual ao quadro anterior (tela parada + cursor imóvel + câmera sem quadro novo), **reutilizar o último buffer `1080×1920`** (via `Arc` ou `copy_from_slice` só quando necessário) — **0 cálculos bilineares**.
  2. **Cache da banda da webcam no modo dividido:** adicionar `generation: u64` ao `CameraSlot` (exatamente igual ao padrão já existente em `SplitImageSlot` em [vertical.rs#L170-L214](file:///d:/DeskRec/src/vertical.rs#L170-L214)!) e guardar `cached_camera_band` em `VerticalState`. Enquanto a webcam não entregar quadro novo (20–30 fps), o `VerticalSink` faz apenas um `memcpy` da faixa `1080×672` (`2,77 MiB`) em vez de reescalar bilinearmente 60×/s.
  3. **Duas tabelas `x_table` separadas** (`screen_x_table` e `cam_x_table`), recalculadas somente quando `(src_w, dst_w, crop.x, crop.width)` mudarem (em vez de `x_table.clear()` 2× por frame).

#### 1.4 Eliminar bloqueio do `DualSink` quando `drop_frames = false` e remover `fallback_pool` redundante
- **Arquivo:** [src/vertical.rs#L1349-L1538](file:///d:/DeskRec/src/vertical.rs#L1349-L1538)
- **Como aplicar:**
  - Com a captura fora do lock (item 1.1) e fila `bounded(3)` de **`Arc<Vec<u8>>`** (que quase não ocupa memória extra porque o `Arc` é compartilhado!), mesmo que `drop_frames = false`, não há trava no WGC. Ainda assim, manter **backpressure independente**: se o usuário quiser evitar congelar o vídeo horizontal quando o vertical engasgar, oferecer fallback ou limitar a espera.
  - Remover `fallback_pool` e `vertical_tx: Mutex<Option<...>>` (usar `Sender` direto no `DualSink` e sinalizar encerramento via `AtomicBool`, ou manter `Option` mutado apenas no `Drop` via `Arc::get_mut` / `Mutex` só se realmente compartilhado).

#### 1.5 Ajustar `encoder_args` (AMF/QSV/NVENC/Software), `STDIN_BUFFER` e `max_fill`
- **Arquivos:** [src/encoder/ffmpeg.rs#L28](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L28), [L59-L130](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L59-L130), [src/ui/mod.rs#L798](file:///d:/DeskRec/src/ui/mod.rs#L798), [L811](file:///d:/DeskRec/src/ui/mod.rs#L811), [src/pipeline/mod.rs#L444](file:///d:/DeskRec/src/pipeline/mod.rs#L444)
- **Como aplicar:**
  1. **AMD AMF (`ffmpeg.rs:98-118`):**
     - Trocar `-pix_fmt yuv420p` por **`-pix_fmt nv12`** (formato nativo do AMF, elimina conversão extra `YUV420p → NV12`, **mesma qualidade 4:2:0**).
     - Adicionar `-usage lowlatency_high_quality` (ou `-usage transcoding` / `-quality quality` se quiser foco máximo em compressão) e **`-async_depth 4`** (em vez de `16` default, evitando 32 frames pendentes em VRAM).
     - Opcionalmente testar `qvbr` com `-qvbr_quality_level 20` vs `cqp` `20` (melhor eficiência visual por byte).
  2. **Software (`libx264`/`libx265` em `ui/mod.rs:798,811` e `ffmpeg.rs:119-128`):**
     - **Não forçar `fast_preset = true` (`ultrafast`)** quando o encoder é de hardware (não muda nada lá) **nem** quando a máquina consegue sustentar `superfast` — manter `superfast` (ou oferecer opção explícita `"Priorizar fluidez"` se a CPU não aguentar), preservando qualidade visual e tamanho de arquivo!
     - Em modo simultâneo com software, passar **`-threads N`** limitado (ex.: `logical_cores / 2` para cada FFmpeg, mínimo `2`, e com `vertical-worker` / `MatteSink` em mente), eliminando *thrashing* de 36 threads em 12 lógicas.
  3. **Pipe e `write_repeated`:**
     - Aumentar `STDIN_BUFFER` (`ffmpeg.rs:28`) de `1 MiB` para **`8 MiB`** (comporta 1 frame 1080p BGRA inteiro ou ~2,7 frames NV12).
     - Reduzir `max_fill` (`pipeline/mod.rs:444`) de `u64::from(fps) * 2` para **`(u64::from(fps) / 4).max(4)`** (~250 ms por iteração), evitando despejar centenas de MB síncronos após um engasgo momentâneo.

#### 1.6 Ajustar `PreviewTap`, `OverlaySink::x_map` e `WindowsCursorTracker`
- **Arquivos:** [src/preview.rs#L31](file:///d:/DeskRec/src/preview.rs#L31), [src/overlay.rs#L420-L422](file:///d:/DeskRec/src/overlay.rs#L420-L422), [src/capture/windows.rs#L1175-L1192](file:///d:/DeskRec/src/capture/windows.rs#L1175-L1192)
- **Como aplicar:**
  - `preview::MIN_INTERVAL`: subir de `25 ms` para **`33 ms`** (alinha com `PREVIEW_TICK` da UI em [ui/mod.rs#L71](file:///d:/DeskRec/src/ui/mod.rs#L71)) e pular `buffer.update()` se a UI ainda não consumiu o último frame (`sequence` não lida). Durante gravação simultânea, `50 ms` (20 fps no preview) libera ainda mais CPU sem afetar o vídeo gravado.
  - `OverlaySink`: armazenar `x_map` em cache dentro da struct (chave `(cam_w, rect.width)`), evitando alocação no heap por quadro.
  - `WindowsCursorTracker`: cachear `window_visible_rect` por `~33–50 ms` (ou se `GetCursorPos` não mudou).

---

### Onda 2 — Redução Massiva de Banda de Pipe e CPU (Zero Deps, Qualidade Idêntica)

#### 2.1 Bilinear separável em 2 passadas (cache L1) + paralelismo por faixas ou SIMD AVX2/SSE2
- **Arquivo:** [src/vertical.rs#L506-L638](file:///d:/DeskRec/src/vertical.rs#L506-L638)
- **Por que é sem perda:** É matematicamente a mesma interpolação bilinear (peso 8-bit `0..=256`), apenas reorganizada:
  1. **2 passadas com cache de 2 linhas (`horiz_row_0`, `horiz_row_1`):** como `1080 → 1920` repete cada linha de origem ~`1,78×` (até `3,56×` no zoom 2×), interpolar horizontalmente uma linha **uma única vez** em um buffer de `1080 × 4 = 4,3 KB` (cabe inteiro no cache L1!) e só fazer blend vertical corta **45%–70%** do trabalho e dos acessos aleatórios à RAM.
  2. **Faixas paralelas ou SIMD (`std::arch::x86_64`):** dividir as `1920` linhas em 2–4 fatias horizontais independentes (ex.: `std::thread::scope` em workers persistentes para não recriar threads por frame) ou usar intrínsecos SSE2/AVX2 (`_mm256_maddubs_epi16` / `_mm256_shuffle_epi8`) processando 8 pixels por ciclo.
  - **Ganho esperado:** `1080×1920` cai de `~8–12 ms` (1T escalar) para **`~1,0–2,5 ms`**, sobrando folga confortável até em `60 fps` (`16,6 ms`).

#### 2.2 Enviar **`NV12`** em vez de `BGRA` nos pipes FFmpeg (**−62,5% de banda e −100% do `swscale`!**)
- **Arquivos:** [src/encoder/mod.rs](file:///d:/DeskRec/src/encoder/mod.rs) (`PixelFormat::Nv12`), [src/encoder/ffmpeg.rs](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L278), [src/pipeline/mod.rs](file:///d:/DeskRec/src/pipeline/mod.rs), [src/vertical.rs](file:///d:/DeskRec/src/vertical.rs)
- **Por que não perde qualidade:** Todos os encoders já convertem o vídeo para 4:2:0 (`yuv420p` ou `nv12`) antes de comprimir. Fazer `BGRA → NV12` (BT.709 limitado ou BT.601 consistente com o `swscale`, usando SIMD/inteiros) no lado Rust **uma única vez**:
  - Reduz cada frame `1920×1080` de **`7,91 MiB` para `2,97 MiB` (−62,5%)**.
  - Em `1080p60` simultâneo, o tráfego total de pipe cai de **`949 MiB/s` para `356 MiB/s`**!
  - Elimina **totalmente** as 2 conversões `swscale` dentro dos processos FFmpeg.
  - **Cuidado importante:** No `VerticalSink`, ao recortar diretamente de `NV12`, alinhar `(crop.x, crop.y)` para múltiplos de `2` (≤ 1 px de passo, imperceptível em vídeo) para preservar os planos `UV` sem inversão de croma — **ou** manter o recorte/escala em `BGRA` e converter para `NV12` **apenas** na saída de cada pipeline (mesmo assim já corta 62,5% dos pipes e 100% do `swscale`, com sub-pixel exato!).

#### 2.3 Reaproveitar a máscara ONNX do `MatteSink` no `VerticalSink` (elimina 2ª rede neural)
- **Arquivos:** [src/segmentation/mod.rs](file:///d:/DeskRec/src/segmentation/mod.rs#L321-L328), [src/face_tracker.rs](file:///d:/DeskRec/src/face_tracker.rs#L51-L58), [src/vertical.rs#L1263-L1286](file:///d:/DeskRec/src/vertical.rs#L1263-L1286)
- **Como aplicar:**
  - Quando `MatteSink` está ativo na mesma câmera principal do modo vertical/simultâneo, publicar uma versão reduzida (`256×144` ou `w4×h4` da máscara `0.0..=1.0` + `version`) em um slot compartilhado.
  - `VerticalSink::push_camera_main` consulta esse slot primeiro e roda apenas `estimate_face_center()` (`< 0,1 ms`). Só aciona o `AsyncFaceTracker` quando a remoção de fundo estiver **desligada**.
  - **Resultado:** corta **50% do custo de IA em CPU** (elimina 1 instância inteira do `tract-onnx`!) com **exatamente o mesmo rastreamento facial**.

#### 2.4 Alternativa complementar: 1 único processo FFmpeg (`-filter_complex`) para cenários sem movimento dinâmico
- **Quando usar:** Se o usuário gravar **câmera fixa sem rastreamento facial** ou **tela centralizada sem seguir cursor** (ou se futuramente integrar controle via `zmq` + `crop`).
- **Exemplo conceitual (AMD AMF + `NV12`):**
  ```text
  ffmpeg -f rawvideo -pixel_format bgra -video_size 1920x1080 -framerate 60 -i - \
    -filter_complex "[0:v]format=nv12,split=2[h][v];[v]crop=608:1080:656:0,scale=1080:1920[vo]" \
    -map "[h]" -c:v h264_amf -usage lowlatency_high_quality -rc cqp -qp_i 20 -qp_p 20 -async_depth 4 horizontal.mp4 \
    -map "[vo]" -c:v h264_amf -usage lowlatency_high_quality -rc cqp -qp_i 20 -qp_p 20 -async_depth 4 vertical.mp4
  ```
- **Ganho:** metade dos pipes, 1 único `format=nv12` (conversão de cor 1× só), 1 único contexto D3D11/AMF na GPU. *(Não substitui o `DualSink` quando o recorte segue cursor/rosto frame a frame sem IPC complexo via `zmq`, conforme detalhado na Seção 4.)*

---

### Onda 3 — Arquitetura Definitiva GPU Zero-Copy (Nível OBS Studio — Requer Aprovação de Dependências/Features)

> **Atenção ([.agent/rules/rules.md](file:///d:/DeskRec/.agent/rules/rules.md#L51)):** Exige habilitar APIs D3D11/HLSL/encoder nativo no `Cargo.toml` (aprovação prévia obrigatória).

- **Por que é o teto teórico de performance:** A textura capturada pelo WGC **já está na VRAM da RX 7600** (`ID3D11Texture2D` BGRA). Hoje fazemos download para RAM → múltiplas cópias CPU → escala bilinear CPU → pipe Windows → upload para VRAM de novo!
- **Arquitetura proposta:**
  1. Manter a textura `ID3D11Texture2D` residente na GPU em `src/capture/windows.rs`.
  2. Executar um **shader HLSL** (`~40–60` linhas) ou `ID3D11VideoProcessor` na GPU para gerar **simultaneamente**:
     - Textura `H` (`NV12`, com PiP composto por alpha blending na GPU)
     - Textura `V` (`NV12 1080×1920`, recorte seguindo cursor/rosto + modo dividido/imagem estática + linha divisória, filtragem bilinear/bicúbica nativa em **`< 0,1 ms`**!)
  3. Encaminhar ambas as texturas `NV12` diretamente para **AMF / NVENC / QSV / Media Foundation** sem nunca tocar na RAM do sistema — ou, como passo intermediário muito mais simples, baixar apenas os dois quadros `NV12` (`2,97 MiB` cada em vez de `7,91 MiB`) para os encoders FFmpeg.
- **Resultado esperado em 1080p60 simultâneo:** CPU de captura/escala/cor cai para **`< 2–3%`**, zero cópias pesadas em RAM, zero travamento mesmo gravando jogos pesados em tela cheia.

---

## 6. Resumo dos Ganhos Esperados (Estimativa Técnica)

| Métrica (`1920×1080` H + `1080×1920` V, `60 fps`) | Atual (`v0.13.0`) | Após Onda 1 | Após Onda 1 + 2 | Após Onda 3 (GPU) |
|---|---:|---:|---:|---:|
| Bloqueio do WGC durante `DualSink`/`Overlay`/`Preview` | **Sim** (lock retido) | **Não** | **Não** | **Não** |
| Travamento com `drop_frames = false` | **Risco crítico** | Mitigado | Mitigado | Eliminado |
| Banda de cópia `DualSink` sem PiP horizontal | `475 MiB/s` | **`0 MiB/s`** | **`0 MiB/s`** | **`0 MiB/s`** |
| Banda de cópia `Pacer` em tela parada | `~950 MiB/s` | **`~0 MiB/s`** | **`~0 MiB/s`** | **`~0 MiB/s`** |
| Banda total nos pipes FFmpeg (em movimento) | `949 MiB/s` (`BGRA`) | `949 MiB/s` | **`356 MiB/s`** (`NV12`) | `0` (nativo) / `356 MiB/s` (híbrido) |
| Tempo da escala bilinear vertical `1080×1920` | `~8–12 ms` (1T) | `0 ms` (parado) / `~8–12 ms` | **`~1–2,5 ms`** (2-pass + faixas/SIMD) | **`< 0,1 ms`** (GPU) |
| Conversões `BGRA → YUV420p` em CPU | **2×** (dentro dos FFmpeg) | **2×** (AMF sem `YUV→NV12`) | **1×** (SIMD/inteiros) | **0×** (GPU) |
| Qualidade no fallback software | `ultrafast` (forçado!) | `superfast` (original) | `superfast` (original) | N/A (HW preferencial) |
| 2ª inferência ONNX (câmera + remoção de fundo) | **2× ONNX em CPU** | **2× ONNX** | **1× ONNX** (reuso de máscara) | **1× ONNX** |

---

## 7. Ordem Recomendada de Execução e Validação

Quando aprovar a implementação, a sequência mais segura e com maior retorno imediato é:

1. **Onda 1 (arquivos: `windows.rs`, `capture/mod.rs`, `vertical.rs`, `overlay.rs`, `encoder/ffmpeg.rs`, `pipeline/mod.rs`, `preview.rs`, `ui/mod.rs`):**
   - Soltar locks antes de `sink.push()` + timer de alta resolução no `Pacer`.
   - `Arc<Vec<u8>>` + `frame_gen` no `DualSink` + skip de quadro repetido + `CameraSlot::generation` + `cached_camera_band` + duas `x_table`.
   - `h264_amf`/`hevc_amf` com `-pix_fmt nv12`, `-async_depth 4`, `-usage lowlatency_high_quality`; remover `fast_preset = true` forçado em software e limitar `-threads`.
   - `STDIN_BUFFER` (`8 MiB`), `max_fill` (`fps / 4`), `PreviewTap` (`33 ms` / `50 ms`), cache de `x_map` e `window_visible_rect`.
2. **Onda 2 (arquivos: `vertical.rs`, `encoder/mod.rs`, `encoder/ffmpeg.rs`, `pipeline/mod.rs`, `segmentation/mod.rs`, `face_tracker.rs`):**
   - Reescrever `crop_scale_bilinear_bgra_rect` em 2 passadas (cache L1) + faixas paralelas persistentes ou SIMD SSE2/AVX2.
   - Suportar `PixelFormat::Nv12` na borda do `FfmpegWriter`.
   - Compartilhar máscara ONNX entre `MatteSink` e `VerticalSink`.
3. **Onda 3 (opcional, após aprovação explícita no `Cargo.toml`):**
   - Prototipar composição + escala + `BGRA→NV12` em D3D11/HLSL na GPU.

### Como validar que não houve perda de qualidade nem regressão
- Executar `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` e compilar com **`cargo build --release`**.
- Comparar vídeos gravados (antes × depois) via `ffprobe`: resolução, codec, `pix_fmt`, duração sincronizada H vs V (`|H - V| < 0,1 s`), taxa de quadros efetiva e **contagem de quadros descartados**.
- Se quiser medir qualidade matemática objetiva em gravação sintética, rodar `ffmpeg -lavfi ssim` e `psnr` comparando o quadro horizontal e o recorte vertical (esperado: **SSIM/PSNR idêntico ou superior** ao retirar `ultrafast`).
- Monitorar no Gerenciador de Tarefas durante `1080p60` em movimento contínuo: uso de CPU total, uso do motor *Video Encode* da GPU, RAM do processo `deskrec.exe` e jitter de inter-frame.
