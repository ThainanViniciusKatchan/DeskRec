# Investigação: lentidão da câmera, atraso na troca de layout e dessincronia de áudio

> **Método:** análise estática do código (nenhuma alteração foi feita e não houve medição com webcam real).
> As causas abaixo são as que o código comprova; cada uma traz uma forma de **confirmar com medição** antes de corrigir.
> Referências no formato `arquivo:linha` (linhas do estado atual do repositório).

## Resumo

| # | Bug | Causa principal | Gravidade | Esforço da correção |
|---|-----|-----------------|-----------|---------------------|
| B1 | Lentidão usando só a câmera | Câmera abre no maior modo (1080p) sem fixar formato/fps, com BGRA cru passando por 2 processos ffmpeg + cópias extras de 8 MB/frame | Alta | Médio |
| B2 | Câmera demora a aparecer ao trocar de layout | Câmera é fechada e reaberta (processo ffmpeg novo + `sleep` + espera de parada) e, fora da gravação, `camera::devices()` roda na thread da UI | Alta | Médio/Alto |
| B3 | Áudio atrasado em relação ao vídeo | Relógios independentes sem alinhamento + preenchimento de silêncio indevido na thread de escrita do áudio | Alta | Baixo/Médio |

Os três se reforçam: a máquina sobrecarregada (B1) causa pausas na thread de escrita do áudio, que insere silêncio e atrasa o áudio (B3.2).

---

## B1 — Lentidão ao usar somente a câmera

### Sintoma
Gravar/pré-visualizar só com a câmera deixa o app pesado e o vídeo "travado" (fps efetivo baixo, quadros repetidos, `descartados` subindo).

### Causas encontradas

**B1.1 — Modo da câmera escolhido sem fixar formato de pixel (provável causa principal de fps baixo).**
- `parse_mode` (`src/camera/mod.rs:387`) escolhe a **maior resolução** listada por `-list_options`, ignorando `pixel_format`/`vcodec`.
- `start` (`src/camera/mod.rs:207-222`) passa só `-video_size` e `-framerate`, sem `-pixel_format` nem `-vcodec mjpeg`. O DirectShow então escolhe sozinho o formato — muitas webcams oferecem 1080p **não comprimido (YUYV) a 5–10 fps** e MJPEG a 30 fps. O fps lido na lista pode ser de um formato e o aberto ser de outro.
- Resultado: câmera entrega poucos quadros; o `fps=…` do filtro duplica quadros e o arquivo parece lento.
- Em ambiente com pouca luz, webcams com exposição automática também derrubam para 7,5–15 fps (limite de hardware).

**B1.2 — Caminho de dados caro: 1080p BGRA (~8,3 MB/quadro, ~250 MB/s a 30 fps).**
```text
dshow → ffmpeg #1 (decodifica MJPEG, converte p/ BGRA) → pipe → thread da câmera
      → SwitchSink → OverlaySink → PreviewTap → fila → thread do encoder
      → cópia `last` → BufWriter → pipe → ffmpeg #2 (BGRA→yuv420p + libx264 crf18)
```
- Tela usa captura por GPU; a câmera passa por **dois processos ffmpeg** e conversões BGRA em CPU.
- `src/pipeline/mod.rs:385-388`: a cada quadro faz `last.copy_from_slice(&frame.data)` (cópia extra de ~8 MB) só para repetir o último quadro.
- `src/camera/mod.rs:258`: `read_exact` de 8 MB por quadro num pipe do Windows (buffer pequeno) → muitas chamadas de sistema.
- Preset fixo `veryfast` com `-crf 18` (`src/encoder/mod.rs:61-71`, `src/encoder/ffmpeg.rs:81-84`) a 1080p é pesado para notebook (a câmera "ACER HD User Facing" sugere um). Não há encoder de hardware.

**B1.3 — Backpressure ruim com `drop_frames = false`.**
- `src/pipeline/mod.rs:136-146`: `tx.send` bloqueia a leitura da câmera; o ffmpeg #1 acumula até `-rtbufsize 256M` (`src/camera/mod.rs:209`) → **latência crescente** e depois quadros perdidos pelo dshow (`-loglevel error` esconde o aviso "real-time buffer too full").

**B1.4 — Pré-visualização na thread da UI.**
- `refresh_preview` → `Preview::stop` (espera até 3 s, `src/camera/mod.rs:30`) e `start_preview` → `camera::start` (`sleep` de 250 ms, `src/camera/mod.rs:282`) rodam no timer da UI (`src/ui/mod.rs:258-291`). A janela congela ao iniciar/trocar a câmera. Viola a regra "UI nunca trava" (`.agent/rules/rules.md` §3).

### Como confirmar
1. `ffmpeg -hide_banner -list_options true -f dshow -i video="<câmera>"` e comparar o fps de cada `pixel_format`/`vcodec` no 1080p.
2. Rodar o ffmpeg do app manualmente com `-loglevel info` e ler o `fps=` real de entrada.
3. Gravar com 720p e comparar CPU/`descartados`.
4. Log temporário: fps real de `CameraSession` (quadros lidos/s) e tempo de cada `push`.

### Correções propostas (em ordem de custo/benefício)
1. **Fixar formato e limitar resolução** em `parse_mode`/`start`: ler também `pixel_format`/`vcodec` da linha, preferir MJPEG (ou o formato que entrega o fps pedido) e passar `-vcodec mjpeg` (ou `-pixel_format`). Limitar o padrão a 1280×720 @ 30 (1080p só se o usuário pedir). `parse_mode` já tem testes; estendê-los em vez de criar novo parser.
2. **Matar a cópia `last`:** trocar por `std::mem::swap(&mut last, &mut frame.data)` e reciclar o buffer antigo (economiza ~250 MB/s de cópia).
3. **Reduzir `-rtbufsize`** (ex.: 64M) e adicionar `-fflags nobuffer -flags low_delay` na entrada dshow para não acumular latência.
4. **Encoder:** usar `ultrafast`/`superfast` quando a fonte for câmera ou a CPU estiver saturada; avaliar `h264_nvenc`/`h264_qsv`/`h264_amf` com detecção (previsto em `.agent/guide/what_is_the_program.md` §2). Exige aprovação de escopo, mas não nova crate.
5. **(Maior)** Entregar `nv12`/`yuv420p` em vez de BGRA (3×–2,7× menos bytes). Exige novo `PixelFormat`; avaliar depois dos itens acima.
6. **Mover o preview da câmera para fora da UI** (ver B2.3).

---

## B2 — Atraso para a câmera aparecer ao trocar de layout

### Sintoma
Ao trocar de layout (com câmera como fonte ou câmera sobreposta/PiP), a imagem demora alguns segundos; durante a gravação o vídeo congela no último quadro nesse intervalo.

### Causas encontradas

**B2.1 — Durante a gravação a câmera é fechada e reaberta a cada troca.**
- `switch_capture` (`src/ui/mod.rs:2139-2210`) → `Overlay::apply` (`:2582`) → `session.stop()` + `camera::start()`; e para câmera-como-fonte `stop_capture` + `start_capture`.
- Comentário em `:2151`: "A webcam só aceita uma sessão", então overlay e fonte principal **não podem coexistir** — o design força fechar/abrir o dispositivo.
- Custo de cada ciclo: `stop` espera o ffmpeg sair via `q\n` (até **3 s**, `src/camera/mod.rs:30,170-176`) + novo processo ffmpeg + abertura do dshow (0,5–2 s) + `sleep` fixo de **250 ms** (`src/camera/mod.rs:32,282`) mesmo quando tudo está OK.
- Enquanto isso o pipeline só repete o último quadro (`src/pipeline/mod.rs:357-374`), então o usuário vê congelamento.

**B2.2 — `shutdown` da câmera é gracioso sem necessidade.**
- O ffmpeg da câmera só escreve rawvideo no `stdout`; não há arquivo para "selar". Esperar `q\n` só adiciona latência.

**B2.3 — Fora da gravação, `camera::devices()` roda na thread da UI.**
- `load_layout` (`src/ui/mod.rs:3070-3078`) chama `refresh_cameras` (`:2733`), que executa `camera::devices()` → **1 ffmpeg para listar + 1 `probe_mode` por câmera**, síncrono, a cada seleção de layout com fonte Câmera ou PiP. O mesmo em `apply_settings` (`:903`, `:908`).
- Já existe `DeviceScan` (`src/ui/mod.rs:94-129`) que faz isso em segundo plano para o botão "Atualizar"; ele não é usado nesses caminhos.
- Depois, `preview_dirty` dispara `refresh_preview` (também na UI, ver B1.4) com debounce de 250 ms (`SETTINGS_DEBOUNCE`, `:67`) e o dshow ainda precisa de ~0,5–2 s para o primeiro quadro.

### Como confirmar
- Log de tempo (`Instant`) em: `camera::start` (spawn → primeiro quadro), `CameraSession::stop`, `refresh_cameras`, `refresh_preview`.
- Ver se a janela "não responde" ao selecionar layout com câmera (indício de B2.3).
- Procurar na gravação o trecho de quadros repetidos coincidente com a troca (B2.1).

### Correções propostas
1. **Câmera única compartilhada (corrige B2.1 de verdade).** Abrir a câmera uma vez e distribuir os quadros por um sink roteador, em vez de abrir uma sessão por uso:
   - A `CameraSession` entrega a um sink único que sempre publica no `CameraSlot` (já existe, `src/overlay.rs:28`) e, **só quando a câmera é a fonte**, também empurra para o `SwitchSink`.
   - Trocar de layout vira apenas virar uma flag (instantâneo), sem fechar o dispositivo.
   - Reaproveitar `CameraTap`/`CameraSlot`/`SwitchSink`; evitar criar estruturas novas além do roteador mínimo.
   - Política de ciclo de vida: abrir ao iniciar a gravação se algum layout salvo usar câmera; fechar ao parar. (Alternativa: manter aberta por N segundos após o último uso. Lembrar do LED de privacidade da webcam.)
2. **Parada rápida:** em `CameraSession::stop`/`shutdown`, dar no máximo ~300 ms de cortesia e então `kill()` (já existe `wait_or_kill`, só reduzir `STOP_TIMEOUT` para a câmera). Corta até 3 s por troca.
3. **Remover o `sleep` fixo de 250 ms** (`EARLY_FAILURE_CHECK`): sondar `child.try_wait()` em laço curto (ex.: 20 ms) até o primeiro quadro chegar ou até ~1 s, retornando assim que o dispositivo abrir.
4. **Tirar da UI:** usar `DeviceScan` (assíncrono) em `load_layout`/`apply_settings` em vez de `refresh_cameras` síncrono; e mover `Preview::stop`/`start_preview` da câmera para uma thread (o resultado volta por `invoke_from_event_loop`/estado já usado no timer do preview).
5. **Cache da enumeração:** guardar `CameraInfo` já probadas; só reenumerar no botão "Atualizar" ou quando o dispositivo falhar. Evita 1+N ffmpeg a cada troca.
6. **Feedback visual:** mostrar "Abrindo câmera…" no preview até o primeiro quadro, para a espera não parecer travamento.

---

## B3 — Atraso do áudio em relação ao vídeo

### Como o app sincroniza hoje
- Vídeo: relógio da sessão nasce em `pipeline::start` (`src/pipeline/mod.rs:307`); cada quadro recebe `pts = started.elapsed()` **na chegada** (`:134`).
- Áudio: arquivos `.m4a` separados, com **relógio próprio** que só começa quando o dispositivo abre (`src/audio/cpal_backend.rs:403`, `started = Instant::now()`).
- Mux (`src/audio/mod.rs:290-358`): `-i video -i audio` sem `-itsoffset`/alinhamento — assume que os dois começam juntos em 0.

### Causas encontradas

**B3.1 — Início desalinhado (Δ de início ignorado).**
Entre o relógio do vídeo (`pipeline::start`, `src/ui/mod.rs:390`) e o início do áudio (`audio::start`, `src/ui/mod.rs:594`) acontecem: ocultar ícones/barra, widget flutuante, `start_capture` (com câmera: `sleep` 250 ms + abertura), criação de thread e abertura do dispositivo (`ready_rx` aguarda até 10 s, `src/audio/cpal_backend.rs:249`). Isso é ~0,3 a >1 s em que o vídeo já corre e o áudio ainda não. O áudio fica **deslocado pelo Δ**, sem compensação. (`audio::start` também roda na thread da UI.)

**B3.2 — Silêncio indevido inserido quando a thread de escrita atrasa (explica o atraso crescente).**
- `src/audio/cpal_backend.rs:415-427`: a cada iteração calcula `expected_frames` pelo relógio de parede e, se `expected > escritos + 50 ms`, **escreve silêncio antes** de gravar o bloco recebido.
- Se a thread ficar parada (CPU saturada por B1, backpressure do ffmpeg de áudio), os blocos reais continuam **na fila**, mas o relógio avança: o código injeta silêncio mesmo sem lacuna real. Depois grava os blocos reais. O silêncio extra **nunca é removido** → áudio atrasa permanentemente, e a cada novo engasgo atrasa mais.
- Só deveria preencher quando **não há dados** (timeout de `recv_timeout`) ou usar o carimbo de captura, não o horário de processamento.

**B3.3 — Latência da câmera não compensada no vídeo.**
- O `pts` é do momento em que o quadro sai do pipe do ffmpeg (`src/camera/mod.rs:260`, sobrescrito em `src/pipeline/mod.rs:134`), não do momento da captura. Webcams USB + `-rtbufsize 256M` + buffering do ffmpeg somam 100–300+ ms: o vídeo mostra o evento depois do som.

**B3.4 — Latência do dispositivo de áudio.**
- O áudio é posicionado pela contagem de amostras desde o primeiro bloco; a latência do endpoint (Bluetooth: 150–300 ms+, WASAPI compartilhado: 10–50 ms) não é descontada. `started` é marcado após `stream.play()`, não no primeiro pacote.

**B3.5 — Fim dos fluxos (menor).**
- Em `finalize_recording_files` (`src/ui/mod.rs:1884-1900`) a câmera/áudio param e só depois `handle.finish()` fixa `end_ms` (`src/pipeline/mod.rs:239-243`): o vídeo recebe cauda de quadros repetidos até esse instante, ficando um pouco mais longo que o áudio.

> **Sinal da dessincronia:** B3.1 e B3.3 tendem a deixar o áudio *adiantado*; B3.2 e B3.4 deixam o áudio *atrasado* (o que foi relatado). Convém medir para saber qual domina no seu equipamento.

### Como confirmar
1. Teste da "palma": bater palma diante da câmera e medir a diferença entre o frame do impacto e o pico de áudio (em qualquer player com avanço quadro a quadro).
2. `ffprobe -show_entries stream=codec_type,start_time,duration -of csv gravacao.mkv` (e nos `.m4a` com "áudio separado"): comparar `start_time` e `duration`.
3. Log em `write_aac` no fim: `captured` × `written` (silêncio incluído). Se `written` ≫ `captured` durante fala contínua, é B3.2.
4. Gravar com a máquina ociosa e depois com carga (câmera 1080p): se o atraso cresce com a carga, B3.2.

### Correções propostas
1. **Âncora comum de tempo (B3.1):** passar o `Instant` de início da sessão (o `started` do `RecordingHandle`) em `AudioRequest` e usá-lo como `started` em `write_aac` no lugar de `Instant::now()`. O laço de preenchimento existente já insere o silêncio inicial equivalente ao Δ, alinhando o áudio ao vídeo sem mexer no mux. (Alternativa: `-itsoffset Δ` no `mux_into_video`, mas o preenchimento resolve também o modo "áudio separado".)
2. **Preencher silêncio só quando falta dado (B3.2):** mover a lógica de `cpal_backend.rs:415-427` para o ramo `Err(RecvTimeoutError::Timeout)` (sem bloco). Quando chegar bloco, gravar direto. Opcional: usar o contador `stats.captured` (amostras realmente entregues pelo dispositivo) para calcular o déficit real, em vez do tempo de processamento.
3. **Compensar latência da câmera (B3.3):** subtrair uma constante de latência estimada do `pts` dos quadros de câmera (ex.: configurável, 100–150 ms), ou usar `-use_wallclock_as_timestamps 1` e carimbar na captura; reduzir buffers (B1 item 3) diminui o problema na origem.
4. **Latência do endpoint (B3.4):** marcar `started` no primeiro pacote real (não em `play()`), usar `InputCallbackInfo` (`capture`/`callback` timestamps do cpal) para estimar a latência e descontá-la; para Bluetooth, oferecer ajuste manual de offset (ms) no layout.
5. **Fechamento coerente (B3.5):** capturar `end_ms` no instante do clique em "Parar" (antes de `stop_and_wait`/`audio.stop`), e pad do áudio final até o mesmo instante.
6. **Mover `audio::start` para fora da UI** (já feito para a parada; falta o início), reduzindo também o Δ.

---

## Ordem de execução sugerida

| Prioridade | Itens | Por quê |
|-----------|-------|---------|
| 1 | B3.2 (silêncio só em timeout), B3.1 (âncora comum) | Mudanças pequenas e localizadas no áudio; corrigem o atraso reportado |
| 2 | B1.1 (fixar formato/limitar 720p), B1.2 (trocar cópia `last` por `swap`) | Maior ganho de fps/CPU na câmera sozinha |
| 3 | B2.2, B2.1-3 (parada rápida, sem `sleep` fixo), B2.3/B2.4 (UI sem enumerar/abrir câmera) | Reduz muito a espera sem mudar a arquitetura |
| 4 | B2.1 (câmera compartilhada) | Elimina o congelamento na troca ao vivo; mudança estrutural |
| 5 | B1.2-5, B3.3/B3.4 | Ajustes finos e medição de latência |

Cada passo respeita o ciclo do projeto (um módulo por vez) e o portão de qualidade: `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo check`, `cargo test`.

## Testes sugeridos
- **Unitário (`pipeline`/`audio`):** simular escritor atrasado com blocos na fila e verificar que `frames_written` ≈ amostras recebidas (sem silêncio extra) — cobre B3.2.
- **Unitário (`camera`):** `parse_mode` escolhendo o formato com o fps pedido e priorizando MJPEG — cobre B1.1.
- **Unitário (`audio`):** com `started` anterior ao primeiro bloco, o arquivo começa com silêncio de duração Δ — cobre B3.1.
- **Manual:** teste da palma antes/depois; troca de layout durante gravação e medição do trecho congelado (meta: < 200 ms).
