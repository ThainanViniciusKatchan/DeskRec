# Relatório Técnico (Revisado): Gravação Simultânea (Horizontal + Vertical) — Pendências e Novas Otimizações

**Projeto:** DeskRec `v0.15.0` (commit `10f2bba` — *optimization in doble recording*)  
**Escopo desta revisão:** auditoria estática do código atual contra o relatório original (`v0.13.0`). Itens já implementados foram removidos do corpo do documento e ficam apenas resumidos na Seção 1; o restante trata **somente do que falta** e de **novas otimizações** encontradas.  
**Ambiente de referência:** Ryzen 5 3600 (6C/12T) · RX 7600 (`h264_amf`/`hevc_amf`) · 32 GB RAM · FFmpeg `N-129398`.

> **Observação:** nenhum arquivo de código foi alterado nesta revisão; apenas este documento foi atualizado. A validação (clippy/testes) está descrita na Seção 5.

---

## 1. O que já foi feito (resumo da revisão)

Quase todo o plano das Ondas 1, 2 e 3 foi implementado. Verificado no código:

| Item do relatório original | Status | Onde foi verificado |
|---|---|---|
| P0-1 / 1.1 — soltar `callback.lock()`/`shared.lock()` antes do `sink.push()` | ✅ Feito | `capture/windows.rs` (`spawn_pacer` clona `Arc<Vec<u8>>` e solta o lock; `sink` fica fora do `Mutex`) |
| P1-2 — `Pacer` com deadline cumulativo + timer de alta resolução | ✅ Feito | `CreateWaitableTimerExW` + `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` (`windows.rs`), `next_tick += interval` nos 3 pacers |
| P0-2 / 2.2 — `NV12` no pipe do FFmpeg (−62,5% de banda, sem `swscale`) | ✅ Feito | `encoder/nv12.rs` (AVX2 + escalar), `PixelFormat::Nv12`, `pipeline/mod.rs` (`encode_nv12`) |
| P0-3 / 2.1 — bilinear separável em 2 passadas + AVX2 + `x_table` em cache | ✅ Feito | `vertical.rs` (`BilinearScratch`, `blend_vertical_opaque_avx2`, teste bit-exato vs escalar) |
| P0-4 / 1.5 — AMF `nv12` + `-usage lowlatency_high_quality` + `-async_depth 4` | ✅ Feito | `encoder/ffmpeg.rs` `encoder_args` |
| P0-4 — software sem `ultrafast` forçado e com `-threads` limitado | ✅ Feito | `ui/mod.rs` (`fast_preset = false`, `dual_software_threads()` = lógicos/2, 2..8) |
| P0-5 / 1.5 — `max_fill` e `STDIN_BUFFER` | ✅ Feito | `max_fill = (fps/4).max(4)`; `STDIN_BUFFER = 8 MiB` |
| P1-1 / 1.2 / 1.4 — `SharedFrame` (`Arc`) + `generation`, sem `copy_from_slice` no `DualSink`, sem `fallback_pool`/`Mutex` no `vertical_tx`, fila `bounded(3)` | ✅ Feito | `capture/mod.rs`, `vertical.rs` (`DualSink`) |
| 1.3 / P1-3 — cache do quadro vertical (`LastRenderKey`) e da banda da webcam (`CameraSlot::generation`, `CachedCameraBand`) | ✅ Feito | `vertical.rs`, `overlay.rs` |
| P1-4 / 2.3 — reuso da máscara ONNX do `MatteSink` no rastreamento facial | ✅ Feito | `SharedPersonMask`, `SharedMaskFaceTracker` (`face_tracker.rs`) |
| P1-5 / 1.6 — `PreviewTap` 33 ms (50 ms no modo duplo) e pular se não consumido | ✅ Feito | `preview.rs` (`MIN_INTERVAL`, `DUAL_MIN_INTERVAL`, `has_unread`) |
| P2-1 — cache de `x_map` no `OverlaySink` | ✅ Feito | `overlay.rs` (`prepare_x_map`, `x_map_key`) |
| P2-2 — cache do retângulo visível no `WindowsCursorTracker` | ✅ Feito | `capture/windows.rs` (`window_visible_rect` com intervalo de cache) |
| P2-3 — remover `Mutex` do `vertical_tx` | ✅ Feito | `DualSink` usa `Sender` direto |
| P2-4 — perfil `release` com `lto = "thin"` | ✅ Já existia | `Cargo.toml` |
| **Onda 3 — compositor D3D11/HLSL na GPU (H + V + PiP + split + `BGRA→NV12` + preview)** | ✅ Feito (híbrido) | `capture/d3d11_gpu.rs` (compute shaders `cs_5_0`), `windows.rs` (`start_gpu_direct`, com fallback para CPU) |

> **Sobre a regra de dependências:** a Onda 3 foi feita **sem nova crate** — apenas ativando as *features* `Win32_Graphics_Direct3D11`, `Direct3D_Fxc`, `Dxgi` e `Dxgi_Common` da crate `windows` já existente. Confirme que isso atende à aprovação exigida em [.agent/rules/rules.md](file:///d:/DeskRec/.agent/rules/rules.md#L51).

---

## 2. O que ainda **não** foi feito (do relatório original)

### 2.1 Zero-copy real até o encoder (resto da Onda 3)
- **Situação atual:** a GPU gera `NV12` na VRAM, mas faz **download para a RAM** (`CopyResource` → staging → `Map` → `Arc<Vec<u8>>`) e envia por **pipe** a dois processos FFmpeg (`2,97 MiB` por quadro 1080p, ~`356 MiB/s` em H+V a 60 fps). É o "passo intermediário híbrido" previsto no relatório.
- **Pendente:** encaminhar as texturas `NV12` direto ao encoder (AMF/NVENC/QSV/Media Foundation), sem tocar na RAM nem no pipe. Exige encoder in-process (bindings nativos/FFmpeg como biblioteca) → **nova dependência, requer aprovação** (`rules.md`). Só vale a pena se, após as otimizações da Seção 3, ainda houver gargalo em 1440p/4K ou jogos pesados.

### 2.2 Alternativa C — um único FFmpeg com `split` (`-filter_complex`)
- **Não implementada** (item 2.4 original). Continua válida **apenas** para enquadramento fixo (sem seguir cursor/rosto). Com o compositor GPU, perdeu prioridade: hoje já existe 1 conversão de cor (na GPU) e o gargalo restante são os 2 pipes — que a Seção 3.4 reduz sem mudar a arquitetura. **Recomendação: manter descartada** salvo necessidade específica.

### 2.3 Itens parciais
| Item | O que falta |
|---|---|
| Caminho CPU (fallback sem GPU / alvo `Camera`) | Continua usando `PixelFormat::Bgra8` + conversão no `pipeline`; funciona, mas o `DualSink` + `VerticalSink` em CPU só roda quando o compositor D3D11 falha. Sem pendência de código, apenas **validar em máquina sem D3D11 compute** (ver Seção 5). |
| Bicúbico/Lanczos no vertical | Relatório citou "bilinear/bicúbico"; hoje só bilinear (CPU e GPU). Só relevante para fontes ≥ 1440p (ver 3.6). |

---

## 3. Novas otimizações encontradas (ordem de prioridade)

### N1 (P0). Readback da GPU é **síncrono** e acontece **com o lock do compositor retido**
- **Onde:** [src/capture/d3d11_gpu.rs](file:///d:/DeskRec/src/capture/d3d11_gpu.rs) `Nv12OutputTarget::readback_nv12` (`CopyResource` seguido imediatamente de `Map(D3D11_MAP_READ)`) e [src/capture/windows.rs](file:///d:/DeskRec/src/capture/windows.rs#L1377-L1558) `render_gpu_tick` (mantém `guard` de `GpuRuntimeState` durante render H + render V + readback H + readback V + preview).
- **Problema:** `Map` sem `D3D11_MAP_FLAG_DO_NOT_WAIT` **bloqueia a CPU até a GPU terminar** a composição (e compete com o jogo/tela capturada). Enquanto isso, `GpuDisplayHandler::on_frame_arrived` precisa do **mesmo `Mutex`** para `ingest_wgc_texture` → o callback do WGC espera o tick inteiro. É exatamente o mesmo padrão de contenção que foi corrigido no caminho CPU (P0-1), reaparecendo no caminho GPU. Com o *frame pool* do WGC pequeno, isso pode causar descarte de quadros novos da tela.
- **Como aplicar (sem novas deps):**
  1. **Anel de staging (2–3 texturas por saída)** com latência de 1 quadro: no tick *N* enfileira `CopyResource` para `staging[N % 3]` e faz `Map` do `staging[(N-1) % 3]` (já concluído pela GPU → sem espera). Custo: +1 quadro (16–33 ms) de latência no vídeo gravado, imperceptível; `pts` continua sendo o do tick de origem.
  2. Alternativa mais simples: `D3D11_QUERY_EVENT` + `Map` com `DO_NOT_WAIT`, reutilizando o quadro anterior (`last_*_nv12`, já existente) enquanto a GPU não terminar.
  3. Reduzir a seção crítica: copiar de `staging` para o `Vec<u8>` **fora** do lock do `GpuRuntimeState` (o contexto D3D11 já está protegido por `ID3D11Multithread::SetMultithreadProtected(true)`).
- **Ganho esperado:** remove o bloqueio do callback WGC e 1–4 ms de espera síncrona por tick (maior em jogos que saturam a GPU).

### N2 (P1). Matriz de cor `BT.601` sem *tags* de cor no arquivo final
- **Onde:** shaders em [d3d11_gpu.rs](file:///d:/DeskRec/src/capture/d3d11_gpu.rs#L112-L120) (`66/129/25`, `-38/-74/112`, `112/-94/-18`), [encoder/nv12.rs](file:///d:/DeskRec/src/encoder/nv12.rs#L47-L56) e [encoder/ffmpeg.rs](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L294-L301) (nenhum `-colorspace`/`-color_primaries`/`-color_trc`/`-color_range`).
- **Problema:** o vídeo é codificado com coeficientes `BT.601`, mas **sem metadados**. Players (Windows, navegadores, YouTube/Reels/TikTok) assumem **`BT.709` para ≥ 720p** → vermelhos/verdes ligeiramente deslocados e saturação alterada. Isso já ocorria antes (swscale também usava 601 sem tag), então **não é regressão**, mas é uma perda de fidelidade de cor corrigível sem custo.
- **Como aplicar:**
  1. Trocar os coeficientes por `BT.709` *limited* (`Y = 16 + 0.1826R + 0.6142G + 0.0620B` etc.) no HLSL (horizontal, vertical) e em `rgb_to_y`/`rgb_to_uv` (+ versão AVX2), e a inversa do preview (`1.164/1.793/0.213/0.533/2.112`).
  2. Adicionar ao `FfmpegWriter` (saída): `-colorspace bt709 -color_primaries bt709 -color_trc bt709 -color_range tv`.
  3. Atualizar os testes que comparam cores esperadas (`d3d11_horizontal_vertical_and_preview_match_expected_colors`, testes de `nv12.rs`).
- **Ganho:** cores idênticas às da tela original em qualquer player. **Custo de CPU/GPU: zero.**

### N3 (P1). Nenhuma prioridade de thread/processo definida (pacer, render e FFmpeg)
- **Onde:** busca por `SetThreadPriority`/`SetPriorityClass`/MMCSS retornou **zero ocorrências**; FFmpeg é criado só com `CREATE_NO_WINDOW` ([ffmpeg.rs#L243-L251](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L243-L251)).
- **Problema:** em jogo/aplicativo pesado, o escalonador do Windows trata o pacer (que precisa acordar a cada 16,6 ms) igual aos demais → jitter e quadros repetidos pelo `write_repeated`. Já o FFmpeg em software (`libx264`) compete em igualdade com o jogo.
- **Como aplicar (usa `windows-sys` já presente, feature `Win32_System_Threading` já ativa):**
  - `SetThreadPriority(THREAD_PRIORITY_ABOVE_NORMAL)` (ou MMCSS "Games"/"Capture" via `AvSetMmThreadCharacteristicsW`, na mesma feature `Win32_System_Threading`) nas threads do `Pacer`/`spawn_gpu_pacer`.
  - `SetPriorityClass(BELOW_NORMAL_PRIORITY_CLASS)` nos FFmpeg **em software** (não no AMF/NVENC), para não roubar CPU do jogo.
- **Ganho:** menos jitter de captura sem custo; menos impacto no FPS do jogo gravado.

### N4 (P2). `BufWriter` de 8 MiB copia cada quadro `NV12` antes do pipe
- **Onde:** [ffmpeg.rs#L28](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L28) e [#L349](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L349), caminho rápido em [#L403-L404](file:///d:/DeskRec/src/encoder/ffmpeg.rs#L403-L404).
- **Problema:** o aumento de `1 MiB → 8 MiB` fez sentido para BGRA, mas um quadro `NV12` 1080p tem ~`2,97 MiB` (< capacidade): `BufWriter` **copia** o quadro para o buffer interno e só depois escreve no pipe (≈ `178 MiB/s` de `memcpy` extra por pipeline a 60 fps). Quadros ≥ capacidade são escritos direto, sem cópia.
- **Como aplicar:** quando `PixelFormat::Nv12`, usar capacidade pequena (ex.: `64 KiB`, forçando *bypass* de `write_all` grande) ou escrever direto no `ChildStdin`. Medir antes/depois (o ganho é pequeno, mas gratuito).

### N5 (P2). Alocações por quadro no preview e buffers `NV12`
- **Onde:** [windows.rs#L1530](file:///d:/DeskRec/src/capture/windows.rs#L1530) (`rgba.to_vec()` a cada preview), `readback_nv12` (`buf.resize(total, 0)` a cada quadro) e `Nv12OutputTarget::take_nv12_buf`.
- **Como aplicar:** reaproveitar o `Vec<u8>` do preview (`PreviewBuffer::update_rgba_direct` já recebe slice; entregar o slice mapeado direto, sem `to_vec`); garantir que `take_nv12_buf` devolva buffer já com `len == total` para `resize` virar *no-op*. Reduz pressão no alocador a 20–30×/s.

### N6 (P2). Downscale por 4 taps em fontes ≥ 1440p (qualidade)
- **Onde:** `linear_clamp` (`D3D11_FILTER_MIN_MAG_MIP_LINEAR`) em `HLSL_HORIZONTAL_NV12` e `HLSL_VERTICAL_NV12`.
- **Problema:** quando a origem é maior que a saída (ex.: tela 4K → recorte 1080×1920, ou preview), amostragem bilinear de 4 taps causa **aliasing/serrilhado**. Para 1080p→1920 vertical (upscale) não há impacto.
- **Como aplicar:** quando `src/dst > 1,5×`, usar *box filter* (média de NxN amostras) no shader. É a única mudança que **melhora** a qualidade visual no caso 4K.

### N7 (P3). Preview do modo simultâneo faz um *readback* extra
- **Onde:** `render_preview_rgba` → `rgba_staging` + `Map` síncrono.
- **Como aplicar:** com o anel de N1, reduzir o preview a 15–20 fps no modo duplo quando a janela está em segundo plano, ou gerar o preview a partir do `NV12` já lido (só plano `Y` + `UV` reduzidos na CPU, sem novo `Map`).

---

## 4. Resumo de ganhos esperados das pendências

| Item | Tipo | Ganho principal | Risco |
|---|---|---|---|
| N1 — anel de staging / sem lock no readback | Fluidez | Elimina bloqueio do WGC no caminho GPU | Médio (+1 quadro de latência) |
| N2 — BT.709 + tags de cor | Qualidade | Cores corretas em qualquer player, custo zero | Baixo (atualizar testes) |
| N3 — prioridades de thread/processo | Fluidez | Menos jitter; menor impacto no jogo | Baixo |
| N4 — bypass do `BufWriter` | CPU/RAM | −~180 MiB/s de `memcpy` por pipe | Baixo |
| N5 — menos alocações | CPU/RAM | Menos *pressure* no alocador | Baixo |
| N6 — box filter em downscale | Qualidade | Sem serrilhado em 1440p/4K | Médio (shader) |
| N7 — preview mais leve | CPU/GPU | Menos readback síncrono | Baixo |
| 2.1 — zero-copy até o encoder | Fluidez máxima | Elimina o download e os pipes | Alto (nova dependência) |

---

## 5. Ordem recomendada e validação

1. **N1** (maior impacto em fluidez) → **N3** → **N2** (qualidade) → **N4/N5** → **N6/N7**.
2. **2.1** somente se, após os itens acima, 1440p/4K ainda travar (exige aprovação de dependência).

### Como validar
- `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` e `cargo build --release`.
- Comparar vídeos H e V com `ffprobe` (resolução, `pix_fmt`, `color_space` — deve passar a mostrar `bt709` após N2 —, duração `|H − V| < 0,1 s`, quadros descartados).
- Testar com GPU compute **indisponível** (forçar falha em `D3D11GpuCompositor::new`) para exercitar o fallback CPU (`DualSink` + `VerticalSink`).
- Monitorar no Gerenciador de Tarefas durante 1080p60: CPU total, *Video Encode* da GPU, RAM do `deskrec.exe` e jitter entre quadros.

### Resultado da verificação desta revisão
- `cargo clippy --all-targets -- -D warnings`: **sem avisos** (build concluído com sucesso).
- `cargo test --release`: testes unitários da biblioteca **160 aprovados / 0 falhas** (3 ignorados) e 17 aprovados no segundo binário. Em `tests/audio.rs`, `system_loopback_records_aac` e `both_sources_record_separate_files` **falharam** (dependem de dispositivo de áudio/loopback da máquina, sem relação com gravação simultânea); como o `cargo` interrompeu ali, `tests/synthetic.rs` e `tests/windows_capture.rs` **não chegaram a rodar** e devem ser executados à parte (`cargo test --release --test synthetic --test windows_capture`).
