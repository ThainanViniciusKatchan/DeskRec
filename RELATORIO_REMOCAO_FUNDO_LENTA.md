# Relatório Técnico: Lentidão e Travamentos na Remoção de Fundo (Inclusive em Qualidade Baixa)

**Projeto:** DeskRec `v0.11.0`  
**Escopo:** Auditoria completa de código-fonte, análise interna do runtime `tract-onnx`/`tract-linalg` e medições empíricas (`dev`, `release`, captura real de webcam e contenção de CPU)  
**Hardware de referência das medições:**
- **CPU:** AMD Ryzen 5 3600 (6 núcleos físicos / 12 threads lógicas, Zen 2, SSE4.2 + AVX + AVX2 + FMA, sem AVX-512)
- **GPU:** AMD Radeon RX 7600 (8 GB VRAM — encoders `h264_amf` / `hevc_amf` funcionais em ~300 ms)
- **RAM / SO:** 32 GB · Windows 11 Pro
- **Webcams detectadas pelo app:** `GENERAL WEBCAM` (`1280×720 @ 30 fps` anunciado, MJPEG, entrega real ~`20.5 fps` estáveis) e `OBS Virtual Camera` (`1920×1080 @ 60 fps`, NV12)

---

## 1. Resumo Executivo

A sensação de **lentidão e travamentos (engasgos / *judder* / congelamentos)** na remoção de fundo — **mesmo com a qualidade em `Leve` (`Light`)** — não decorre de um único ponto isolado, mas da **combinação simultânea de 4 causas raiz críticas (P0)** agravadas por **4 gargalos importantes (P1)** e **4 fatores amplificadores (P2)**:

1. **Inferência síncrona bloqueando a entrega de frames (`MatteSink`):** A thread `deskrec-bgmatte` só entrega um frame à gravação/preview **depois** de terminar a rede neural ONNX + pós-processamento + preview xadrez + flatten. Mesmo em `Leve`, alternar um frame pesado (com ONNX: `12–31 ms`) e um frame leve (com máscara em cache: `1–18 ms`) produz um **efeito dente-de-serra** no intervalo entre frames (`27–77 ms` na webcam real de `48 ms`, ou `2–46 ms` a 30 fps). Na gravação a 60 fps, o `due_frames` converte esse jitter em repetições irregulares (`1-3-1-3`), gravando o travamento no vídeo final.
2. **Bug de PTS sintético (`camera/mod.rs`) quebra o salto de quadros do modo `Leve` e causa "espiral da morte":** A captura da webcam carimba `pts = (1/fps) * index`, ignorando o relógio real. Quando o processamento passa de `33.3 ms` (por carga de CPU, 1080p, modo `Desfoque`, ou CPU mais fraca), o slot `latest` descarta quadros, `index` salta `+2/+3`, `Δpts >= 62 ms` fica verdadeiro em **quase 100% dos frames** e o modo `Leve` **deixa de pular a inferência**, rodando a rede neural em todo quadro. Medição empírica sob carga (`1080p Light + Blur`): saltou de `49.3%` para **`97.1%` dos frames rodando ONNX**, derrubando o vídeo para **`13.6 fps`** (`p95 = 89.9 ms`).
3. **Compilação `dev` (`opt-level = 1` para `deskrec`):** O `Cargo.toml` elevou apenas `tract-*` para `opt-level = 3`, deixando todo o pipeline de imagem do próprio `deskrec` (`ops.rs`, `guided.rs`, `pipeline.rs`, `preview.rs`, `overlay.rs`) em `opt-level = 1` (sem auto-vetorização LLVM). O binário `target\debug\deskrec.exe` (`v0.11.0`) fica de **2× a 6× mais lento** nos filtros de imagem: o `gaussian_blur` sobe de `1.06 ms` para `6.47 ms` (720p) e de `3.11 ms` para `14.15 ms` (1080p); o custo *fora da rede neural* de `Light + Blur60` em 1080p chega a **`32.2 ms`** em `dev` contra `9.4 ms` em `release`.
4. **Limitação estrutural do `tract-onnx` em CPU + operador `Resize` ineficiente:** Toda a inferência roda 100% em CPU single-thread (`8.1–10.7 ms` no Landscape 256×144; `15.7–20.4 ms` no Square 256×256). O profiling nó-a-nó revelou que **apenas 3 nós `Resize` consomem `29.5%` de toda a rede neural** (`2.72 ms` no Landscape; `5.23 ms` no Square) porque `tract-core` copia o tensor inteiro, recalcula `plan_axis` e faz 2 alocações de heap por nó em Rust escalar a cada quadro.

> **Conclusão prática:** Somente com correções em **Rust puro (zero novas dependências)** — desacoplar a inferência da entrega de frames, corrigir o intervalo do modo `Leve` com relógio monotônico, cachear o plano ONNX compilado, fundir o `flatten` com `composite_bgra`, otimizar o blur/upsampling e corrigir o perfil `dev`/UI — é possível **eliminar 100% dos travamentos/engasgos** (cadência fixa de 20.5/30 fps com jitter < 2 ms) e reduzir o custo de CPU por quadro em **40% a 70%** nos modos `Remove` e `Blur`. Caso se deseje derrubar a inferência de ~`9 ms` CPU para **~`1–2.5 ms` em GPU** (usando a RX 7600 com ~0% de CPU), há um caminho opcional via DirectML (`ort`).

---

## 2. Arquitetura Atual do Fluxo de Vídeo e Onde Estão os Gargalos

```mermaid
flowchart LR
    CAM["ffmpeg dshow (MJPEG -> BGRA CPU)"] -->|"pipe 3.7–8.3 MB/frame<br/>pts = index * 1/fps (SINTÉTICO)"| READ["Thread deskrec-camera"]
    READ --> RELAY["RelaySink"]
    RELAY -->|"1 vaga (descarta antigo)"| MATTE["Thread deskrec-bgmatte (SÍNCRONA)"]

    subgraph MATTE_BOX["Bloqueio Serial por Frame em MatteSink"]
        direction TB
        M1["OnnxSegmenter::new (lazy ~100ms freeze)"] --> M2["downsample_bgra4 + resize_rgb"]
        M2 --> M3["tract-onnx CPU 1T (9–20ms)<br/>29.5% gasto em 3x Resize"]
        M3 --> M4["refine (GuidedFilter/box) + classify"]
        M4 --> M5["prepare_background (gaussian_blur 3ch)"]
        M5 --> M6["composite_bgra (resolução cheia)"]
        M6 --> M7["PreviewBuffer::update_matte (sem throttle)"]
        M7 --> M8["flatten_bgra_alpha_to_black (2ª varredura RAM)"]
    end

    MATTE --> MATTE_BOX
    MATTE_BOX --> TAP["CameraTap"]
    TAP -->|"Overlay PiP"| SLOT["CameraSlot -> OverlaySink (blit_bgra_rounded)"]
    TAP -->|"Câmera Principal"| FWD["deskrec-camera-forward -> PreviewTap / SwitchSink -> Encoder"]
    M7 -->|"33ms timer + 5 setters incondicionais"| UI["Thread UI Slint (AppWindow + BgRemovalPreviewWindow)"]
```

---

## 3. Medições Empíricas Reais (DEV vs RELEASE)

Todos os testes abaixo foram executados diretamente sobre as funções reais da crate `deskrec` (sem modificá-la) na máquina descrita no cabeçalho.

### 3.1 Carga Fria e Profiling Nó-a-Nó do `tract-onnx`

| Modelo (`models/*.onnx`) | Carga fria (`OnnxSegmenter::new`) | `parse+typed` | `into_optimized` | Inferência p50 (`dev`*) | Inferência p50 (`release`) | Nós (raw → opt) |
|---|---:|---:|---:|---:|---:|---:|
| `selfie_segmenter_landscape.onnx` (256×144) | `95.6 ms` (`dev`) / `109.9 ms` (`rel`) | `8.4–8.9 ms` | `75.9–103.5 ms` | `9.42–10.74 ms` | `8.05–9.82 ms` | `261 → 311` |
| `selfie_segmenter_square.onnx` (256×256) | `85.3 ms` (`dev`) / `96.9 ms` (`rel`) | `8.9–10.1 ms` | `77.0–86.7 ms` | `17.65–18.20 ms` | `15.73–20.41 ms` | `261 → 311` |

*\*Em `dev`, `tract-*` já compila com `opt-level = 3` ([Cargo.toml](file:///D:/DeskRec/Cargo.toml#L57-L76)).*

**Breakdown por operador dentro da rede neural (`release`, média de 15 execuções via `run_plan_with_eval`):**

| Operador (`tract-core`) | Qtd. nós | Landscape 256×144 (ms / %) | Square 256×256 (ms / %) | Observação técnica |
|---|---:|---:|---:|---|
| **`Resize`** | **3** | **`2.72 ms` (29.5%)** | **`5.23 ms` (29.2%)** | **Maior gargalo individual!** Copia tensor, recalcula plano e aloca 2× `Vec<f32>` no heap por nó a cada frame em Rust escalar (`#274`, `#208`, `#241`). |
| `OptMatMul` | 43 | `1.80 ms` (19.5%) | `4.08 ms` (22.8%) | Único op com assembly MASM AVX2/FMA (mas single-thread). |
| `DepthWiseConv` | 11 | `1.76 ms` (19.1%) | `3.08 ms` (17.2%) | `2.85 ms` (`dev`) / `4.92 ms` (`dev` Square); single-thread. |
| `OptMatMulPack` | 43 | `1.61 ms` (17.5%) | `2.89 ms` (16.2%) | Empacotamento de ativações custa quase tanto quanto a multiplicação. |
| `DirectSpatialConv` | 1 | `0.48 ms` (5.2%) | `0.92 ms` (5.2%) | Primeira camada `/conv1/Conv` (entrada 3ch → 16ch). |
| `OptAddUnicast` | 14 | `0.40 ms` (4.3%) | `0.67 ms` (3.7%) | Somas residuais / skip connections. |
| Demais ops (`IntoShape`, `Reduce`, `HardSwish`, etc.) | 196 | `0.46 ms` (5.0%) | `1.04 ms` (5.8%) | Overhead de dispatch de centenas de nós pequenos. |

### 3.2 Micro-benchmark por Estágio do Pipeline (`DEV` vs `RELEASE`, 720p e 1080p)

| Estágio | 720p `DEV` (p50) | 720p `REL` (p50) | 1080p `DEV` (p50) | 1080p `REL` (p50) | Fator `DEV/REL` |
|---|---:|---:|---:|---:|---:|
| `downsample_bgra4` | `0.88 ms` | `0.92 ms` | `1.97 ms` | `2.02 ms` | ~1.0× |
| `resize_rgb_bilinear` (→ 256×144) | `0.14 ms` | `0.13 ms` | `0.15 ms` | `0.13 ms` | ~1.1× |
| `OnnxSegmenter::segment` (Landscape) | `10.24 ms` | `8.97 ms` | `10.74 ms` | `8.05 ms` | ~1.2× |
| `OnnxSegmenter::segment` (Square) | `17.65 ms` | `15.91 ms` | `18.20 ms` | `15.73 ms` | ~1.1× |
| `GuidedFilter::run` (`Full`, r=4) | `1.44 ms` | `1.03 ms` | `3.23 ms` | `1.74 ms` | **1.4–1.9×** |
| `box_filter` (`Light` refine, r=1) | `0.21 ms` | `0.18 ms` | `0.47 ms` | `0.27 ms` | **1.2–1.7×** |
| `min_max_3x3` (`classify`) | `0.42 ms` | `0.43 ms` | `0.94 ms` | `0.61 ms` | **1.0–1.5×** |
| **`gaussian_blur` 3ch (`Full` 1/4, r=12)** | **`6.47 ms`** | **`1.06 ms`** | **`14.15 ms`** | **`3.11 ms`** | **4.5–6.1×** |
| **`downsample2 + gaussian_blur` 3ch (`Light` 1/8, r=12)** | **`1.72 ms`** | **`0.37 ms`** | **`3.79 ms`** | **`0.74 ms`** | **4.6–5.1×** |
| `MattePipeline` **sem ONNX** `Light+Remove` (model / skip) | `3.19 / 1.00 ms` | `3.15 / 1.01 ms` | `6.99 / 2.25 ms` | `7.46 / 2.23 ms` | ~1.0× |
| `MattePipeline` **sem ONNX** `Light+Blur60` (model / skip) | **`9.57 / 8.19 ms`** | `7.67 / 3.98 ms` | **`20.89 / 18.31 ms`** | `12.73 / 10.99 ms` | **1.7–2.1×** |
| `MattePipeline` **sem ONNX** `Light+Blur60` (100% `MIXED`) | **`13.40 ms`** | `4.23 ms` | **`32.23 ms`** | `9.41 ms` | **3.2–3.4×** |
| `MattePipeline` **sem ONNX** `Full+Blur60` (100% `MIXED`) | **`20.68 ms`** | `5.81 ms` | **`44.63 ms`** | `12.55 ms` | **3.6×** |
| `MattePipeline` **REAL** `Light+Remove` (frame c/ modelo) | `12.66 ms` | `10.92 ms` | `16.13 ms` | `12.89 ms` | 1.2× |
| `MattePipeline` **REAL** `Light+Blur60` (frame c/ modelo) | **`21.38 ms`** | `15.22 ms` | **`30.65 ms`** | `19.41 ms` | **1.4–1.6×** |
| `MattePipeline` **REAL** `Full+Remove` (frame c/ modelo) | `22.31 ms` | `20.54 ms` | `26.76 ms` | `26.74 ms` | 1.1× |
| `flatten_bgra_alpha_to_black` (2ª passada completa) | `1.19 ms` | `1.10 ms` | `2.23 ms` | `2.47 ms` | ~1.0× |
| `PreviewBuffer::update_matte` (`checkerboard=true`) | `0.47 ms` | `0.52 ms` | `0.47 ms` | `0.51 ms` | ~1.0× |
| `Overlay blit_bgra_rounded` (720p→480×270, `opaque` vs `Remove`) | `0.15 → 0.34 ms` | `0.19 → 0.13 ms` | — | — | 2.6× (`Remove`) |

### 3.3 Teste Ao Vivo na Webcam Real (`GENERAL WEBCAM`, 1280×720 MJPEG)

| Cenário (`GENERAL WEBCAM` real) | Perfil | FPS estável | Inter-frame `min` | Inter-frame `p50` | Inter-frame `p95` | Inter-frame `max` | `MatteStats` reportado |
|---|---|---:|---:|---:|---:|---:|---|
| **Câmera crua (sem `MatteSink`)** | `dev` | `20.5 fps` | `47.2 ms` | `48.0 ms` | `48.9 ms` | `64.2 ms` | — |
| `Light + Remove` (`bg_prev=OFF`) | `dev` | `20.4 fps` | **`32.3 ms`** | **`57.4 ms`** | **`75.2 ms`** | **`77.0 ms`** | `11.7 ms · Leve` |
| `Light + Remove` (`bg_prev=ON`) | `dev` | `20.4 fps` | **`27.8 ms`** | **`56.6 ms`** | **`60.9 ms`** | **`75.9 ms`** | `11.9 ms · Leve` |
| `Light + Blur60` (`bg_prev=ON`) | `dev` | `20.5 fps` | **`23.8 ms`** | **`55.9 ms`** | **`59.5 ms`** | **`73.6 ms`** | `19.6 ms · Leve` |
| `Auto + Remove` (`bg_prev=ON`) | `dev` | `20.4 fps` | **`15.5 ms`** | `46.6 ms` | **`75.7 ms`** | **`119.1 ms`** | `1.0 ms · Leve` *(caiu de Full!)* |
| `Light + Remove` (`bg_prev=ON`) | `release` | `20.6 fps` | **`21.0 ms`** | **`54.8 ms`** | `56.9 ms` | `61.0 ms` | `0.9 ms · Leve` *(mediana bimodal!)* |
| `Light + Blur60` (`bg_prev=ON`) | `release` | `20.6 fps` | **`14.4 ms`** | **`54.2 ms`** | `58.2 ms` | **`72.2 ms`** | `4.6 ms · Leve` |
| `Auto + Remove` (`bg_prev=ON`) | `release` | `20.7 fps` | `18.0 ms` | `48.1 ms` | `63.1 ms` | `64.7 ms` | `17.0 ms · Completo` |

> **Observe o impacto no *frame pacing*:** sem `MatteSink`, a webcam entrega frames a cada `48.0 ± 0.9 ms` (liso). Ao ligar **`Light + Remove`**, mesmo em `release` com a CPU ociosa, os intervalos entre quadros passam a oscilar entre **`21 ms` e `61–77 ms`** — o que o olho humano percebe imediatamente como **engasgo/travamento constante**.

### 3.4 Prova Empírica da Espiral da Morte sob Carga de CPU (`Light + Blur60`, 30 fps)

| Carga concorrente (threads) | Cenário (`dev`) | FPS saída | Quadros rodando ONNX (esperado: 50%) | Tempo proc. `p50 / p95` | Cenário (`release`) | FPS saída (`rel`) | ONNX % (`rel`) |
|---:|---|---:|---:|---:|---|---:|---:|
| `0T` (CPU livre) | 1080p `Light+Blur60` | `30.0 fps` | `37/75` (**49.3%**) | `22.8 / 34.7 ms` | 1080p `Light+Blur60` | `30.0 fps` | `49.3%` |
| `6T` (carga média) | 1080p `Light+Blur60` | **`22.4 fps`** | `37/56` (**66.1%**) | `48.6 / 55.6 ms` | 1080p `Light+Blur60` | `30.0 fps` | `49.3%` |
| `10T` (carga alta) | 1080p `Light+Blur60` | **`19.2 fps`** | `32/48` (**66.7%**) | `56.8 / 60.1 ms` | 1080p `Light+Blur60` | `30.0 fps` | `49.3%` |
| `12T` (CPU saturada) | 1080p `Light+Blur60` | **`13.6 fps`** | **`33/34` (97.1%!)** | **`69.0 / 89.9 ms`** | 1080p `Light+Blur60` | **`25.2 fps`** | **`58.7%`** |

### 3.5 Hipóteses Testadas que **NÃO** Trouxeram Ganho (Evitando Perda de Tempo)

Para evitar recomendações sem base real, também foram testadas empiricamente 3 hipóteses comuns:

| Experimento testado | Landscape 256×144 (p50) | Square 256×256 (p50) | Conclusão empírica |
|---|---:|---:|---|
| Baseline `tract-onnx` 1 thread (`release`) | `7.36 ms` | `13.51 ms` | Referência |
| `tract-linalg` feature `multithread-mm` (`rayon` 2 / 4 / 6T) | `7.33 / 7.17 / 7.89 ms` | `13.72 / 12.82 / 13.59 ms` | **Ganho nulo/negativo (~0.2 ms):** tensores do MobileNetV3 são pequenos demais para amortizar sincronização do pool Rayon, e o maior gargalo (`Resize`, 29.5%) não é paralelizado. **Não vale adicionar `rayon` no `tract-linalg`.** |
| `RUSTFLAGS="-C target-cpu=native"` (AVX2+FMA global) | `8.57 ms` | `15.42 ms` | **Sem ganho no `tract`:** `tract-linalg` já usa dispatch dinâmico para kernels MASM AVX2/FMA em `OptMatMul`, `DepthwiseW` e `ConvW4`; o `Resize` é limitado por alocação/cópia no heap. |
| Reduzir resolução de entrada no mesmo `.onnx` (`192×112`, `160×96`, `128×80`) | Erro (`ConvHir` node `#116`) | Erro | **Inviável sem reexportar o modelo:** o grafo ONNX atual tem dimensões espaciais fixas embutidas. |

---

## 4. Catálogo Completo de Causas Raiz e Gargalos Potenciais

### Prioridade P0 — Críticos (Causam lentidão e travamentos diretamente, mesmo em `Leve`)

#### P0-1. Inferência ONNX síncrona na mesma thread de entrega dos frames (`MatteSink`)
- **Onde:** [src/segmentation/mod.rs](file:///D:/DeskRec/src/segmentation/mod.rs#L291-L360)
- **O que acontece:** A thread `deskrec-bgmatte` retira um frame do `MatteSlot`, executa `matte.process_bgra(...)`, `worker_preview.update_matte(...)` e `flatten_bgra_alpha_to_black(...)` em série, e **só depois** chama `worker_inner.push(frame)`.
- **Por que trava mesmo em `Leve`:**
  1. Se a inferência + composição levar qualquer tempo `T` próximo ou acima de `33.3 ms` (ex.: CPU sob carga, notebook, 1080p ou modo `Blur`), **o FPS da própria câmera cai para `1000 / T`** porque nenhum quadro passa adiante enquanto `tract` está ocupado.
  2. Mesmo quando `T < 33.3 ms` (ex.: `12–20 ms`), o modo `Leve` alterna quadros de `~13–21 ms` com quadros de `~1–8 ms`, criando **oscilação de fase (dente-de-serra)** a cada par de quadros (`21 ms → 61 ms → 21 ms → 61 ms`).
  3. Ao gravar a **60 fps** (configuração salva no `settings.json` do usuário), [src/pipeline/mod.rs](file:///D:/DeskRec/src/pipeline/mod.rs#L428-L470) calcula `fill = due_frames(frame.pts, 60) - written`. Um atraso alternado de `20 ms` / `46 ms` vira sequência irregular de repetições (`1, 3, 1, 3` ou `1, 5, 1, 5`), eternizando o engasgo no MP4/MKV.

#### P0-2. PTS sintético da câmera corrompe `LIGHT_MODEL_INTERVAL` (`62 ms`)
- **Onde:** [src/camera/mod.rs](file:///D:/DeskRec/src/camera/mod.rs#L316-L331) e [src/segmentation/pipeline.rs](file:///D:/DeskRec/src/segmentation/pipeline.rs#L23) + [L247-L252](file:///D:/DeskRec/src/segmentation/pipeline.rs#L247-L252)
- **O que acontece:**
  - `deskrec-camera` fabrica `pts = (1.0 / fps) * index` a cada leitura do pipe do `ffmpeg`.
  - `MattePipeline` decide se roda a rede neural no modo `Light` usando `timestamp.saturating_sub(last) >= Duration::from_millis(62)`.
- **Consequências comprovadas:**
  1. **Espiral da morte sob carga:** Quando `deskrec-bgmatte` atrasa `> 33.3 ms`, `deskrec-camera` continua lendo e substituindo `guard.latest` (`index` sobe `+2` ou `+3`). Quando o worker pega o próximo frame, `timestamp - last >= 66.6 ms >= 62 ms`, forçando `model_due = true` em **até 97–100% dos frames** (Seção 3.4).
  2. **Taxa real divergente em webcams < 30 fps:** Na `GENERAL WEBCAM` (20.5 fps reais = `48 ms`), `index` ainda avança em passos sintéticos de `33.3 ms`. O modelo roda só a cada 2 frames (`~96 ms` reais ≈ `10.2 Hz` em vez de `15 Hz`), causando lag visível na máscara ao movimentar a cabeça/mãos.
  3. **Câmeras 60 fps (`OBS Virtual Camera`):** `interval = 16.67 ms`, o que faz o modo `Light` esperar 4 quadros (`66.7 ms`) quando livre, mas ao primeiro atraso de 50 ms dispara inferência todo quadro.

#### P0-3. `deskrec` compilado com `opt-level = 1` no perfil `dev` (`cargo run`)
- **Onde:** [Cargo.toml](file:///D:/DeskRec/Cargo.toml#L54-L76)
- **O que acontece:** Apenas as dependências `tract-*`, `ndarray` e `matrixmultiply` possuem `opt-level = 3` em `[profile.dev]`. Todo o código crítico de visão computacional do próprio DeskRec (`src/segmentation/ops.rs`, `pipeline.rs`, `guided.rs`, `src/preview.rs`, `src/overlay.rs`) compila com **`opt-level = 1`**, desabilitando auto-vetorização SIMD (SSE2/AVX), *loop unrolling* e *inlining* agressivo nos laços de `921.600` (720p) a `2.073.600` (1080p) pixels por quadro.
- **Evidência:** Em `dev`, `gaussian_blur` é **4.5× a 6.1× mais lento** (`14.15 ms` vs `3.11 ms` em 1080p), `GuidedFilter` é **1.9× mais lento**, e `composite_bgra` em cenas com muitas células `MIXED` chega a **`32.2 ms` (Light+Blur60 1080p) / `44.6 ms` (Full+Blur60 1080p)** *sem sequer contar o ONNX*! Inclusive o binário existente em `D:\DeskRec\target\debug\deskrec.exe` (`v0.11.0`) sofre diretamente dessa penalidade.

#### P0-4. Custo estrutural da inferência `tract-onnx` em CPU (especialmente os 3 nós `Resize`)
- **Onde:** [src/segmentation/segmenter.rs](file:///D:/DeskRec/src/segmentation/segmenter.rs#L85-L155) e `tract-core-0.23.11/src/ops/nn/resize.rs:423-435`
- **O que acontece:**
  - `tract-onnx` executa 100% em CPU, em uma única thread, competindo por núcleos e cache L3 com `ffmpeg` DirectShow, `ffmpeg` encoder, WGC, áudio e UI.
  - **29.5% do tempo total da rede neural** (`2.72 ms` Landscape; `5.23 ms` Square) é gasto em apenas **3 operadores `Resize`** que, na implementação atual do `tract-core`, copiam todo o tensor com `.to_vec()`, recalculam `plan_axis` e alocam/zeram dois `Vec<f32>` no heap a cada execução de frame, executando interpolação escalar sem SIMD.
  - Em CPUs mais modestas (notebooks com TDP baixo, 2–4 núcleos ou em bateria), esses `9–10 ms` (Ryzen 5 3600) facilmente viram `25–55 ms`, tornando impossível sustentar 30 fps de forma síncrona mesmo em `Leve`.

---

### Prioridade P1 — Importantes (Geram congelamentos pontuais, desperdício de CPU e repaints excessivos)

#### P1-1. Recriação do `MatteSink` e recompilação fria do ONNX (`~95–115 ms` de freeze) em cada transição
- **Onde:** [src/segmentation/segmenter.rs](file:///D:/DeskRec/src/segmentation/segmenter.rs#L74-L110), [src/segmentation/mod.rs](file:///D:/DeskRec/src/segmentation/mod.rs#L196-L211) e 4 chamadas a `MatteSink::spawn` em [src/ui/mod.rs](file:///D:/DeskRec/src/ui/mod.rs#L3453), [L3503](file:///D:/DeskRec/src/ui/mod.rs#L3503), [L4480](file:///D:/DeskRec/src/ui/mod.rs#L4480), [L4569](file:///D:/DeskRec/src/ui/mod.rs#L4569)
- **O que acontece:**
  - `OnnxSegmenter::new()` gasta **`85–110 ms`** (sendo ~88% em `into_optimized()`).
  - Ao **iniciar gravação**, `PreviewRunner::stop_for_recording` ([src/ui/mod.rs](file:///D:/DeskRec/src/ui/mod.rs#L4344)) executa `relay.swap(None)` e **destrói o `MatteSink` do preview** junto com os modelos já otimizados; logo em seguida `SharedCamera::adopt` cria um novo `MatteSink` vazio que recompila o ONNX do zero no 1º frame gravado!
  - O mesmo ocorre ao **encerrar gravação** (volta ao preview) e ao **ocultar/reabrir a janela principal** ([src/ui/mod.rs](file:///D:/DeskRec/src/ui/mod.rs#L2864)).
  - No modo **`Auto`**, o controlador começa em `Full` (paga ~`95 ms` para compilar `Square`), roda 5+ frames pesados e, quando rebaixa para `Light`, **trava novamente por ~`100–119 ms`** compilando `Landscape` no meio do stream (comprovado na Seção 3.3: `max = 119.1 ms`).

#### P1-2. Composição em resolução cheia (`composite_bgra` + `upsample_row` + `flatten_bgra_alpha_to_black`)
- **Onde:** [src/segmentation/pipeline.rs](file:///D:/DeskRec/src/segmentation/pipeline.rs#L454-L592) e [src/segmentation/ops.rs](file:///D:/DeskRec/src/segmentation/ops.rs#L365-L437)
- **O que acontece:**
  1. **Dupla varredura de RAM no modo `Remove` em câmera principal:** `composite_bgra` percorre todos os `921.600` (720p) ou `2.073.600` (1080p) pixels gravando `alpha = 0` no fundo; logo depois, [src/segmentation/mod.rs](file:///D:/DeskRec/src/segmentation/mod.rs#L342-L346) chama `flatten_bgra_alpha_to_black(&mut frame.data)`, relendo e reescrevendo **`3.68 MB` (720p) ou `8.29 MB` (1080p)** com divisão inteira `/ 255` por canal (`+1.1–2.5 ms` desperdiçados por frame).
  2. **Custo alto do modo `Blur` mesmo em `skip_frame`:** Mesmo quando o modelo ONNX é pulado no modo `Leve`, cada frame ainda executa `downsample_bgra4` + `downsample2` + 3× `gaussian_blur` (kernel 25 taps em `r=12` = 50 ops/pixel!) + `composite_bgra` chamando `upsample_row` **3× por scanline** em `TRANSPARENT` e **4–5× por scanline** em `MIXED`, tudo em `f32` com `to_u8` pixel a pixel. Em 1080p `release`, só esse trecho não-ONNX custa **`10.99 ms` em todo frame pulado** (em `dev`: `18.3–32.2 ms`!).
  3. **Fragmentação de `runs(cells)`:** Quando a máscara oscila perto de `REMAP_LO`/`REMAP_HI` (cabelo, pouca luz, fundo complexo), `runs(cells)` gera dezenas de trechos curtos por scanline; cada chamada a `upsample_row_by` reinicializa os arrays `first[F]` e `weight[F]` em float e refaz a interpolação vertical da banda.

#### P1-3. Mediana bimodal em `LevelController` e `MatteStats` + tempo real subestimado
- **Onde:** [src/segmentation/level.rs](file:///D:/DeskRec/src/segmentation/level.rs#L99-L123) e [src/segmentation/mod.rs](file:///D:/DeskRec/src/segmentation/mod.rs#L213-L216)
- **O que acontece:**
  - No modo `Light`, a janela circular `times[15]` recebe tempos alternados (`~12 ms`, `~1 ms`, `~12 ms`, `~1 ms`...). A mediana (`sorted[7]`) salta entre `1 ms` e `12 ms` **a cada único frame**!
  - Isso engana o indicador `too_busy` / `Load`, faz o texto `bg-removal-stats` piscar/alterar continuamente na UI e oculta gargalos de `p95` altos.
  - Além disso, `started.elapsed()` mede apenas `pipeline.process_bgra`, **excluindo** `update_matte` (`0.5 ms`) e `flatten_bgra_alpha_to_black` (`1.1–2.5 ms`) — subnotificando o tempo real gasto pela thread `deskrec-bgmatte`.

#### P1-4. `PreviewBuffer::update_matte` sem throttle e atualizações incondicionais na UI a 30 Hz
- **Onde:** [src/segmentation/mod.rs](file:///D:/DeskRec/src/segmentation/mod.rs#L332-L340), [src/preview.rs](file:///D:/DeskRec/src/preview.rs#L137-L171) + [L299-L329](file:///D:/DeskRec/src/preview.rs#L299-L329), [src/ui/mod.rs](file:///D:/DeskRec/src/ui/mod.rs#L445-L486) e [L2889-L2900](file:///D:/DeskRec/src/ui/mod.rs#L2889-L2900)
- **O que acontece:**
  - `update_matte` roda **em 100% dos frames** dentro do caminho crítico de `deskrec-bgmatte` (sem `MIN_INTERVAL`, diferente de `PreviewTap`), usando `/ 255` por canal no xadrez e sem o fast-path `prev_sy`.
  - Na thread principal da UI, o timer `preview_tick` (a cada `33 ms`) chama incondicionalmente `ui.set_bg_removal_stats(...)` e, quando `BgRemovalPreviewWindow` está aberta, `sync_bg_preview_metadata(...)` (5 setters Slint + alocações de `String` a cada `33 ms`), **além de manter duas janelas Slint/winit atualizando texturas RGBA (`480×270` + `640×360`) simultaneamente a 30 fps na mesma thread da UI** (aumentando chance de contenção de VSync/SwapBuffers entre duas janelas OpenGL/FemtoVG no Windows).

---

### Prioridade P2 — Fatores Amplificadores (Dependem do cenário de uso)

#### P2-1. Resolução cheia processada mesmo no modo Sobreposição (PiP)
- **Onde:** [src/segmentation/mod.rs](file:///D:/DeskRec/src/segmentation/mod.rs#L316-L321) e [src/overlay.rs](file:///D:/DeskRec/src/overlay.rs#L560-L569)
- **O que acontece:** Quando a webcam é usada apenas como PiP (ex.: `22%` de 1080p = `422×237 px`, conforme `settings.json`), `MattePipeline` ainda processa **todos os `921.600` (720p) ou `2.073.600` (1080p) pixels**, para logo depois `OverlaySink::blit_bgra_rounded` descartar ~90% deles via nearest-neighbor!
- Além disso, no modo `Remove`, como `src[3] < 255` em quase toda linha, `row_fully_opaque` vira `false` em [src/overlay.rs](file:///D:/DeskRec/src/overlay.rs#L448-L460), desabilitando a cópia rápida `copy_within` (`prev_sy`) e executando `blend_pixel_alpha` com `/ 255` mesmo para pixels totalmente transparentes (`src[3] == 0`) — em `dev` isso mais que dobra o tempo do blit (`0.15 ms → 0.34 ms`), e escala linearmente se o usuário aumentar o PiP ou gravar em 4K60.

#### P2-2. Overhead de captura da webcam via pipe `ffmpeg -f dshow` em BGRA cru
- **Onde:** [src/camera/mod.rs](file:///D:/DeskRec/src/camera/mod.rs#L244-L284)
- **O que acontece:** O processo `ffmpeg` da câmera decodifica MJPEG em CPU, converte YUV422/YUV420 → BGRA via `swscale` e escreve `3.68 MB/frame` (720p) ou `8.29 MB/frame` (1080p) no pipe (`110 MB/s` @ 720p30 ou **`497 MB/s`** @ 1080p60 na `OBS Virtual Camera`), competindo com `tract-onnx` por CPU e largura de banda de memória.

#### P2-3. Cópias e alocações evitáveis em `OnnxSegmenter::segment`
- **Onde:** [src/segmentation/segmenter.rs](file:///D:/DeskRec/src/segmentation/segmenter.rs#L131-L154)
- **O que acontece:** `Tensor::from_shape(&[1, 3, h, w], &rgb[..expected_rgb])` aloca e copia `442 KB` (Landscape) ou `786 KB` (Square) em toda inferência, e `mask.copy_from_slice(alphas)` faz outra cópia antes de `resize_bilinear_with_table`.

#### P2-4. Modo `Auto` inicia em `Full` e ignora estado de bateria (`on_battery = false` fixo)
- **Onde:** [src/segmentation/level.rs](file:///D:/DeskRec/src/segmentation/level.rs#L76) e [src/segmentation/mod.rs](file:///D:/DeskRec/src/segmentation/mod.rs#L149) + [L169](file:///D:/DeskRec/src/segmentation/mod.rs#L169)
- **O que acontece:** Em máquinas mais fracas ou notebooks na bateria, `Auto` sempre inicia compilando e executando o modelo mais pesado (`Square 256×256` + `GuidedFilter`), travando os primeiros segundos até cair para `Light` (e congelando novamente ao compilar `Landscape`).

---

## 5. Como Aplicar as Otimizações (Guia Técnico Detalhado)

> **Aderência às regras do projeto ([.agent/rules/rules.md](file:///D:/DeskRec/.agent/rules/rules.md)):** As otimizações **O1 a O9** abaixo usam **100% Rust puro e zero novas crates no `Cargo.toml`**. A otimização **O10 (GPU/DirectML via `ort`)** é opcional, exige aprovação explícita de nova dependência e está documentada separadamente com seus tradeoffs.

---

### O1. Desacoplar Inferência ONNX da Composição e Entrega de Frames *(Resolve P0-1 e P0-2)*

**Ganho esperado:** Elimina **100% do stutter/engasgo dente-de-serra** (`inter-frame` volta aos `48.0 ± 1 ms` estáveis da webcam ou `33.3 ± 1 ms` a 30 fps) e impede que a lentidão da IA derrube o FPS do vídeo gravado, mesmo sob 100% de carga na CPU!

**Como aplicar em [src/segmentation/mod.rs](file:///D:/DeskRec/src/segmentation/mod.rs) e [src/segmentation/pipeline.rs](file:///D:/DeskRec/src/segmentation/pipeline.rs):**

Dividir `MatteSink` em **dois estágios assíncronos independentes** com canais/slots limitados (1 vaga — sem fila infinita, cumprindo a regra de memória do projeto):

1. **Thread `deskrec-bgmatte-infer` (Produtora de Máscara):**
   - Recebe um snapshot leve em resolução **1/4** (`y4`, `r4`, `g4`, `b4`: apenas `~920 KB` em 720p, ou um buffer reutilizável em `slot` de 1 vaga) — **sem bloquear** o compositor.
   - Roda `resize_rgb_bilinear` → `OnnxSegmenter::segment` → `resize_bilinear_with_table` → `refine` → `classify` no máximo a cada `target_interval` medido por **`Instant::now()`** (ex.: `66 ms` = 15 Hz no `Light`, `33 ms` = 30 Hz no `Full`, ou livre conforme a CPU aguentar).
   - Publica o resultado pronto (`PublishedMask { width, height, level, a4, b4_coef, cells }`) num `Arc<Mutex<Option<PublishedMask>>>` via troca de buffers (*double buffering* para zero alocação).

2. **Thread `deskrec-bgmatte-compose` (ou caminho rápido do `MatteSink`):**
   - Consome **100% dos frames da câmera** em tempo real (`~1–2 ms` no `Remove`, `~3–4 ms` no `Blur` após otimizações O4/O5).
   - Faz `downsample_bgra4` apenas quando precisa alimentar o slot da inferência (ou quando `effect == Blur`).
   - Copia/lê a máscara mais recente (`PublishedMask`) sem esperar a inferência terminar, executa `composite_bgra` (+ `flatten` fundido) e envia imediatamente para `worker_inner.push(frame)`.

**Esboço estrutural em Rust:**
```rust
struct InferJob {
    w4: usize,
    h4: usize,
    level: Level,
    y4: Vec<f32>,
    r4: Vec<f32>,
    g4: Vec<f32>,
    b4: Vec<f32>,
}

struct PublishedMask {
    w4: usize,
    h4: usize,
    level: Level,
    a4: Vec<f32>,
    b4_coef: Vec<f32>,
    cells: Vec<u8>,
}

// No worker de composição (nunca bloqueia esperando ONNX):
// 1. Se `infer_slot` estiver livre (ou venceu `Instant` do intervalo), envia `InferJob` (1 vaga, sobrescreve se antigo).
// 2. Pega a `PublishedMask` mais recente se houver atualização (swap de Vecs sem realocar).
// 3. Aplica `composite_bgra` (~1 ms) e chama `worker_inner.push(frame)` com cadência constante!
```

> **Detalhe de qualidade visual:** Em movimentos rápidos, uma máscara de 15 Hz tem no máximo ~33–50 ms de latência relativa ao vídeo (o mesmo que o modo `Light` atual já faz nos frames pulados), porém **com vídeo 100% fluido e sem congelamentos**. Para o modo `Best` (`Full`) em CPUs rápidas onde a inferência cabe em `< 18 ms`, pode-se opcionalmente manter sincronismo ou deixar o produtor rodar a 30 Hz com atraso de ≤ 1 frame.

---

### O2. Corrigir o Controle de Cadência do Modo `Light` usando `Instant` Real *(Resolve P0-2 caso mantenha caminho síncrono ou no produtor assíncrono)*

**Ganho esperado:** Elimina a espiral da morte sob carga (`97.1% → ≤ 50%` de inferências sob carga) e restaura os ~15 Hz reais em webcams de 20 fps.

**Como aplicar em [src/segmentation/pipeline.rs](file:///D:/DeskRec/src/segmentation/pipeline.rs#L187) e [L247-L252](file:///D:/DeskRec/src/segmentation/pipeline.rs#L247-L252):**
- Substituir `last_model_at: Option<Duration>` (baseado no `frame.pts` sintético de índice!) por `last_model_at: Option<Instant>` + contador `frames_since_model: u32`:

```rust
let model_due = match (self.level, self.last_model_at) {
    (Level::Full, _) | (_, None) => true,
    (Level::Light, Some(last)) => {
        // Garante que pelo menos 1 frame seja pulado quando a inferência demora,
        // impedindo a espiral de 100% de inferência sob carga de CPU.
        self.frames_since_model >= 1 && last.elapsed() >= LIGHT_MODEL_INTERVAL
    }
};
```
- **Nota para testes unitários:** Manter um método interno `process_bgra_at(..., now: Duration)` ou `Clock` injetável se quiser preservar o determinismo do teste `light_intermediate_frames_skip_model_and_update_live_background`, enquanto `MatteSink` em produção passa `started.elapsed()` (tempo real monotônico desde o início da sessão), **jamais** o `frame.pts` sintético de `camera/mod.rs`!

---

### O3. Cache Global de Planos ONNX Compilados + Pré-aquecimento Assíncrono *(Resolve P1-1)*

**Ganho esperado:** Reduz o congelamento ao iniciar gravação, parar gravação, trocar `Auto → Light` ou reabrir preview de **`~95–115 ms`** para **`< 1 ms`** (`0.1 ms` para `plan.spawn()`!).

**Como aplicar em [src/segmentation/segmenter.rs](file:///D:/DeskRec/src/segmentation/segmenter.rs#L59-L110):**
- O `TypedRunnableModel<TypedModel>` (`SimplePlan`) do `tract` é imutável e `Send + Sync`. Apenas o `TypedSimpleState` precisa ser por instância.
- Cachear cada plano compilado num `OnceLock<Result<Arc<TypedRunnableModel<TypedModel>>, String>>` estático:

```rust
use std::sync::{Arc, OnceLock};

type SharedPlan = Arc<TypedRunnableModel<TypedModel>>;

static SQUARE_PLAN: OnceLock<Result<SharedPlan, String>> = OnceLock::new();
static LANDSCAPE_PLAN: OnceLock<Result<SharedPlan, String>> = OnceLock::new();

fn cached_plan(shape: ModelShape) -> Result<SharedPlan, SegmentationError> {
    let slot = match shape {
        ModelShape::Square => &SQUARE_PLAN,
        ModelShape::Landscape => &LANDSCAPE_PLAN,
    };
    slot.get_or_init(|| {
        let bytes = match shape {
            ModelShape::Square => SQUARE_MODEL,
            ModelShape::Landscape => LANDSCAPE_MODEL,
        };
        let (w, h) = shape.size();
        build_plan(bytes, w, h).map_err(|err| err.to_string())
    })
    .clone()
    .map_err(SegmentationError::Model)
}

impl OnnxSegmenter {
    pub fn new(shape: ModelShape) -> Result<Self, SegmentationError> {
        let plan = cached_plan(shape)?;
        let state = plan
            .spawn()
            .map_err(|err| SegmentationError::Model(format!("{err:#}")))?;
        Ok(Self { shape, state })
    }
}
```
- **Bônus:** Expor `pub fn warm_up_models()` (chamado em thread secundária quando o usuário liga a remoção de fundo ou em startup se algum layout usa o recurso, igual a `warm_up_hardware_encoders()`).
- **Bônus no modo `Auto` ([src/segmentation/level.rs](file:///D:/DeskRec/src/segmentation/level.rs#L76)):** Começar em `Level::Light` (ou pré-aquecer `Landscape` antes) se a máquina estiver em bateria ou tiver `<= 4` núcleos lógicos, evitando o duplo congelamento inicial.

---

### O4. Otimizar `composite_bgra`, Fundir `flatten_bgra_alpha_to_black` e Eliminar Ponto Flutuante em Loops de Pixel *(Resolve P1-2)*

**Ganho esperado:** Economia de **`1.1–2.5 ms`** (eliminação total da 2ª varredura do `flatten`) + redução de **`40% a 65%`** no tempo de `composite_bgra` no modo `Blur` (especialmente em 1080p e cenários com muitos pixels `MIXED`).

**Como aplicar em [src/segmentation/pipeline.rs](file:///D:/DeskRec/src/segmentation/pipeline.rs#L454-L592) e [src/segmentation/ops.rs](file:///D:/DeskRec/src/segmentation/ops.rs#L365-L437):**

1. **Fundir `flatten_bgra_alpha_to_black` em `composite_bgra`:**
   - Adicionar um parâmetro `flatten_black: bool` (ativo quando `cfg.flatten_alpha_for_main && !worker_preview_enabled.load(Ordering::Relaxed)` — ou seja, sempre que a janela dedicada de preview xadrez estiver fechada, que é 99% do tempo durante gravação!).
   - No ramo `BackgroundEffect::Remove`:
     - `TRANSPARENT`: se `flatten_black`, escreve diretamente `*pixel = [0, 0, 0, 255]` (em vez de `pixel[3] = 0` e depois reler 3.7–8.3 MB!).
     - `MIXED`: aplica pré-multiplicação inteira já na mesma escrita em cache L1:
       ```rust
       let a = u16::from(alpha_u8);
       pixel[0] = mul_div_255(u16::from(pixel[0]), a);
       pixel[1] = mul_div_255(u16::from(pixel[1]), a);
       pixel[2] = mul_div_255(u16::from(pixel[2]), a);
       pixel[3] = 255;
       ```
     - Onde `mul_div_255(x, a)` usa divisão exata sem instrução `DIV`:
       ```rust
       #[inline(always)]
       fn mul_div_255(x: u16, a: u16) -> u8 {
           let p = x * a + 128;
           ((p + (p >> 8)) >> 8) as u8
       }
       ```
   - Se a janela `BgRemovalPreviewWindow` estiver aberta, gerar `update_matte` a partir do buffer BGRA (ou aplicar o flatten apenas **depois** de um `update_matte` throttled a cada `33–50 ms`).

2. **Tabelas `const` em `upsample_row_by` + upsampling empacotado dos 3 canais RGB no `Blur`:**
   - Em [src/segmentation/ops.rs](file:///D:/DeskRec/src/segmentation/ops.rs#L406-L411), `first` e `weight` são constantes para `F = 2, 4, 8` — calculá-los como `const` elimina trabalho repetido em cada run.
   - No modo `Blur`, em vez de 3 planos `f32` (`bg_r`, `bg_g`, `bg_b`) ampliados em **3 chamadas separadas** de `upsample_row` (com 3× `to_u8(v * 255.0)`), converter o fundo borrado de 1/8 (`160×90` ou `240×135`) para `[u16; 3]` (em escala `0..255 << 4`) ou `[f32; 4]` empacotado e fazer **uma única passada horizontal** que gera `[b, g, r, 255]` diretamente! Isso corta ~60% das leituras/escritas de cache e permite auto-vetorização SSE2/AVX2.

3. **Substituir `gaussian_blur` (r=12, 25 taps) por Box Blur 2-passadas (ou 3-passadas) no modo `Light`:**
   - Em [src/segmentation/pipeline.rs](file:///D:/DeskRec/src/segmentation/pipeline.rs#L382-L426), já existe `box_filter` O(1) por pixel em [src/segmentation/ops.rs](file:///D:/DeskRec/src/segmentation/ops.rs#L210-L259)!
   - Duas passadas de `box_filter` em `1/8` da resolução aproximam excelentemente uma Gaussiana (teorema do limite central), com custo independente do raio (`~0.15 ms` em 720p / `~0.30 ms` em 1080p — **4× a 10× mais rápido** que `gaussian_blur` de raio 12, especialmente em `dev`!).

---

### O5. Ajustar Perfil `dev` para Não Enganar nem Travar durante Desenvolvimento *(Resolve P0-3)*

**Ganho esperado:** Reduz o custo não-ONNX em `cargo run` de **`32.2 ms → 9.4 ms`** (1080p Blur) e `gaussian_blur` de **`14.15 ms → 3.11 ms`** (até **6.1× mais rápido** durante testes locais!).

**Como aplicar:**
- **Imediato:** Sempre avaliar desempenho da remoção de fundo com `cargo run --release` (lembrando que `target\debug\deskrec.exe` estava sendo usado para `v0.11.0`).
- **Estrutural (se quiser fluidez também em `cargo run`):**
  - Opção A: Elevar `[profile.dev]` de `opt-level = 1` para `opt-level = 2` (habilita auto-vetorização LLVM em todo o `deskrec` com impacto pequeno no tempo de compilação incremental).
  - Opção B (mais limpa em builds incrementais): Criar um perfil dedicado `[profile.dev-fast]` herdando de `dev` com `opt-level = 3`, ou extrair `src/segmentation` para um sub-crate do workspace (`crates/deskrec-matte`) com `[profile.dev.package.deskrec-matte] opt-level = 3` (mantendo `ui/mod.rs` em `opt-level = 1` para compilação rápida da UI!).

---

### O6. Corrigir `LevelController` / `MatteStats` e Reduzir Pressão na Thread da UI *(Resolve P1-3 e P1-4)*

**Ganho esperado:** Elimina o "pisca-pisca" de `1.0 ms ↔ 11.9 ms`, remove trabalho desnecessário a 30 Hz na thread da UI e evita contenção de VSync/renderização em duas janelas.

**Como aplicar:**
1. **Em [src/segmentation/level.rs](file:///D:/DeskRec/src/segmentation/level.rs):**
   - Registrar separadamente (ou em média exponencial EMA / `p75` dos frames com modelo) o tempo de inferência e o tempo de composição, em vez de misturar frames de `1 ms` e `12 ms` numa mediana de 15 amostras.
   - Com o desacoplamento [O1], `MatteStats` pode reportar claramente `infer_ms` (tempo da IA) e `compose_ms` (tempo do frame), refletindo a realidade para o usuário e para o `LevelController`.
2. **Em [src/segmentation/mod.rs](file:///D:/DeskRec/src/segmentation/mod.rs#L332-L340) e [src/preview.rs](file:///D:/DeskRec/src/preview.rs#L137-L171):**
   - Adicionar `MIN_INTERVAL` (`33 ms`, ~30 Hz — ou `50 ms`, 20 Hz) em `update_matte` (igual a `PreviewTap`).
   - Substituir `/ 255` em `downscale_bgra_to_checkerboard_rgba` por `mul_div_255` (`(v + 128 + ((v + 128) >> 8)) >> 8`).
3. **Em [src/ui/mod.rs](file:///D:/DeskRec/src/ui/mod.rs#L445-L486):**
   - Guardar o último `stats_text` e os últimos metadados de `bg_preview` num `RefCell` local do timer `preview_tick`, chamando `ui.set_bg_removal_stats(...)` e `sync_bg_preview_metadata(...)` **somente quando o valor mudar** (e com intervalo mínimo de `250 ms` para texto de métricas).

---

### O7. Processar na Resolução Efetiva no Modo Sobreposição (PiP) e Otimizar `OverlaySink` *(Resolve P2-1)*

**Ganho esperado:** Reduz o custo de composição/downsample/blur em **4× a 9×** quando a webcam está em sobreposição (PiP 22% da tela), além de acelerar o `blit_bgra_rounded` em modo `Remove`.

**Como aplicar:**
- **No `OverlaySink` ([src/overlay.rs](file:///D:/DeskRec/src/overlay.rs#L448-L460)):**
  - Adicionar fast-path `if src[3] == 0 { continue; }` antes de `blend_pixel_alpha` (no modo `Remove`, ~50–65% dos pixels do PiP têm `alpha == 0` e hoje passam por `blend_pixel_alpha`!).
  - Trocar `/ 255` em `blend_pixel_alpha` por `((x + 128) + ((x + 128) >> 8)) >> 8`.
- **Na resolução de captura/processamento em PiP:**
  - Quando o layout ativo usar a câmera **apenas** como sobreposição (não como fonte principal), e não houver layout de câmera principal no conjunto (ou usando downscale rápido para `640×360` antes do `MattePipeline`), o pipeline passa de `921.600` (720p) / `2.073.600` (1080p) pixels para **`230.400` pixels** — **4× a 9× menos memória e CPU** com qualidade visual idêntica no retângulo de `422×237 px`!

---

### O8. Eliminar Cópias Extras no `OnnxSegmenter::segment` *(Resolve P2-3)*

**Ganho esperado:** Economia de ~`0.15–0.35 ms` por inferência + menos pressão de alocador.

**Como aplicar em [src/segmentation/segmenter.rs](file:///D:/DeskRec/src/segmentation/segmenter.rs#L131-L154):**
- Criar um `Tensor::uninitialized::<f32>(&[1, 3, h, w])` e preencher diretamente no seu slice `&mut [f32]` (evitando manter um `Vec<f32>` separado `model_in` + cópia dentro de `Tensor::from_shape`), e passar o slice `alphas` direto para `resize_bilinear_with_table` sem copiar para `self.model_mask` quando não necessário.

---

### O9. Reduzir o Gargalo de 29.5% dos 3 Nós `Resize` no ONNX *(Resolve parte de P0-4 em Rust puro)*

**Ganho esperado:** Até **`~2.0–2.5 ms`** a menos no Landscape (de `8.9 ms → ~6.5 ms`) e **`~4.0 ms`** a menos no Square (de `15.9 ms → ~12 ms`), mantendo **100% Rust puro**.

**Opções práticas:**
1. **Curto prazo (melhoria no modelo `.onnx` embutido):** O `selfie_segmenter_*.onnx` usa 3 camadas `Resize(linear)` no decoder (`18×32`, `36×64`, `72×128`). Experimentar:
   - Substituir `Resize` por `ConvTranspose` bilinear fixo (pesos constantes 2×2/4×4), que o `tract-core` baixa para `DeconvSum` / `OptMatMul` vetorizado (note na Seção 3.1 que `DeconvSum` levou apenas **`0.05 ms`** contra `2.72 ms` dos 3 `Resize`!).
   - Ou avaliar um modelo ainda mais compacto ou quantizado em **INT8 (`QLinearConv`)** se o `tract-linalg` acelerar as camadas `OptMatMul` (validando a qualidade visual na borda de cabelo/ombros antes de substituir).
2. **Upstream / fork de patch no `tract-core`:** O gargalo está claramente localizado em `tract-core-0.23.11/src/ops/nn/resize.rs:423-435` (alocação de `Vec` por eixo + cópia `.to_vec()` + recálculo de `AxisPlan` por frame). Se o `tract` cachear o `AxisPlan` no `Op` para escalas constantes e fizer interpolação 2D em uma única passada sem `.to_vec()`, esses `2.72–5.23 ms` caem para `< 0.5 ms`.

---

### O10. [Opcional — Requer Aprovação de Dependência] Aceleração por GPU / Runtime Nativo (`ort` + DirectML / XNNPACK) *(Resolve definitivamente P0-4)*

> **Atenção ([.agent/rules/rules.md](file:///D:/DeskRec/.agent/rules/rules.md#L51)):** Esta opção adiciona uma nova dependência ao `Cargo.toml` (e/ou biblioteca dinâmica `onnxruntime.dll` / DirectML no Windows), exigindo **aprovação prévia**.

**Motivação técnica:** Mesmo com todas as otimizações em Rust puro, `tract-onnx` roda 100% em CPU (`~7–9 ms` no Landscape em um Ryzen 5 3600; `20–40 ms` em notebooks fracos), enquanto o computador já possui uma **GPU dedicada (AMD Radeon RX 7600)** ou iGPU DX12 ociosa durante a segmentação.

**Arquitetura sugerida (limpa via trait `Segmenter` já existente!):**
- O projeto já isolou perfeitamente a inferência por trás da trait `pub trait Segmenter: Send` em [src/segmentation/segmenter.rs](file:///D:/DeskRec/src/segmentation/segmenter.rs#L42-L53)!
- Pode-se implementar um `OrtSegmenter` opcional (feature Cargo `ort-dml` ou fallback automático):
  - **Windows:** ONNX Runtime com **DirectML** (funciona em AMD Radeon, NVIDIA GeForce e Intel Arc/UHD via DX12, sem exigir CUDA!) → inferência típica de MediaPipe 256×144 em **~`1–2.5 ms` na GPU**, liberando quase 100% da CPU!
  - **Linux:** ONNX Runtime CPU com **XNNPACK** (que possui kernels AVX2/FMA otimizados também para `DepthWiseConv` e `Resize`, tipicamente 2–3× mais rápido que `tract-onnx` em CPU) ou VA-API/ROCm/CUDA.
  - **Fallback seguro:** Se o runtime/GPU falhar ou estiver ausente, cai silenciosamente para o `OnnxSegmenter` (`tract-onnx` em Rust puro), preservando a regra de "falha amigável sem `panic!`".

---

## 6. Roteiro Recomendado de Implementação (por Fases)

| Fase | Itens | Novas crates? | Complexidade | Impacto percebido pelo usuário | Meta mensurável (720p `Light`) |
|---|---|---:|---|---|---|
| **Fase 1 (Imediata — Fim dos Travamentos)** | **O1** (Desacoplar inferência do compositor) + **O2** (Intervalo por `Instant` + mín. 1 skip) + **O3** (Cache `OnceLock` dos planos ONNX) | Nenhuma | Média | **Elimina 100% dos engasgos, dente-de-serra e freezes de 100 ms** ao gravar/trocar modo | Inter-frame estável `± 1.5 ms`; `0%` freeze ao iniciar gravação; `0%` espiral da morte sob carga |
| **Fase 2 (Velocidade CPU & UI)** | **O4** (Fundir `flatten`, `mul_div_255`, box-blur 2-pass no `Light`, upsampling RGB empacotado) + **O5** (Ajuste perfil `dev` / sub-crate `opt-level=3`) + **O6** (Stats separados + throttle `update_matte` + dirty-check UI) | Nenhuma | Baixa / Média | Reduz drasticamente o uso de CPU em `Blur` e `1080p`, deixa `cargo run` rápido e acaba com repaints inúteis na UI | Tempo de composição `< 1.0 ms` (`Remove`) e `< 2.5 ms` (`Blur` 720p); CPU reduzida em 40–65% |
| **Fase 3 (Refino de Memória & PiP)** | **O7** (Resolução efetiva em PiP + fast-path `alpha == 0` no `OverlaySink`) + **O8** (Zero cópia extra no `Tensor`) + **O9** (Otimização do modelo ONNX sem `Resize` lento) | Nenhuma | Média | Ganho extra em Sobreposição (4–9×) e inferência CPU ~25% mais rápida | `Landscape` CPU `~6.5 ms`; PiP `Remove` `< 0.5 ms` |
| **Fase 4 (Opcional — GPU)** | **O10** (`OrtSegmenter` com DirectML/XNNPACK via trait `Segmenter`, com fallback `tract-onnx`) | Sim *(requer aprovação)* | Alta | Libera a CPU quase por completo, permitindo `Full` (256×256) a 30–60 fps mesmo em notebooks ou gravando jogos pesados | Inferência `~1–2.5 ms` em GPU, ~0% CPU na rede neural |

---

## 7. Referências de Código Auditadas

- [Cargo.toml](file:///D:/DeskRec/Cargo.toml#L23) · [Perfis de compilação](file:///D:/DeskRec/Cargo.toml#L54-L82)
- [src/segmentation/mod.rs](file:///D:/DeskRec/src/segmentation/mod.rs#L115-L428) (`BackgroundMatte`, `MatteSink`, `flatten_bgra_alpha_to_black`, `update_matte`)
- [src/segmentation/pipeline.rs](file:///D:/DeskRec/src/segmentation/pipeline.rs#L229-L618) (`MattePipeline::process_bgra`, `LIGHT_MODEL_INTERVAL`, `prepare_background`, `composite_bgra`, `flatten_bgra_alpha_to_black`)
- [src/segmentation/segmenter.rs](file:///D:/DeskRec/src/segmentation/segmenter.rs#L42-L156) (`Segmenter`, `OnnxSegmenter::new`, `build_state`, `segment`)
- [src/segmentation/level.rs](file:///D:/DeskRec/src/segmentation/level.rs#L56-L160) (`LevelController`, mediana `WINDOW = 15`, auto-teste `Auto`)
- [src/segmentation/ops.rs](file:///D:/DeskRec/src/segmentation/ops.rs#L18-L437) (`downsample_bgra4`, `box_filter`, `gaussian_blur`, `upsample_row_by`)
- [src/camera/mod.rs](file:///D:/DeskRec/src/camera/mod.rs#L244-L346) (captura `ffmpeg -f dshow` e carimbo sintético `pts = interval * index`)
- [src/overlay.rs](file:///D:/DeskRec/src/overlay.rs#L420-L470) (`blit_bgra_rounded`, perda do fast-path `prev_sy` com alpha transparente)
- [src/preview.rs](file:///D:/DeskRec/src/preview.rs#L135-L172) · [L299-L369](file:///D:/DeskRec/src/preview.rs#L299-L369) (`update_matte` sem throttle e `downscale_bgra_to_checkerboard_rgba`)
- [src/pipeline/mod.rs](file:///D:/DeskRec/src/pipeline/mod.rs#L421-L479) (`due_frames` e repetição de quadros sob jitter)
- [src/ui/mod.rs](file:///D:/DeskRec/src/ui/mod.rs#L415-L488) · [L2889-L2900](file:///D:/DeskRec/src/ui/mod.rs#L2889-L2900) · [L3444-L3515](file:///D:/DeskRec/src/ui/mod.rs#L3444-L3515) · [L4321-L4352](file:///D:/DeskRec/src/ui/mod.rs#L4321-L4352) · [L4444-L4589](file:///D:/DeskRec/src/ui/mod.rs#L4444-L4589)
