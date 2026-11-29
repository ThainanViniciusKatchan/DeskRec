# Guia do Projeto e Governança de Código

## 1. O que é o programa

Um gravador de tela desktop nativo para **Windows e Linux**, escrito em **Rust puro**, focado em leveza, estabilidade e interface direta ao ponto.

### Pilares do Produto

- **Leveza real:** Executável pequeno e baixo consumo de CPU/RAM (zero WebView, zero Electron/Tauri).
- **Segurança contra perda de dados:** Gravação sempre em contêiner resiliente (`.mkv` ou MP4 fragmentado) para não corromper o vídeo em quedas de energia ou travamentos.
- **Interface nativa:** Construída em **Slint**, responsiva e totalmente desacoplada do motor de gravação.

### O que o programa NÃO é (Fora de escopo)

- Não é editor de vídeo (cortes, efeitos, timeline).
- Não é suite de transmissão ao vivo complexa estilo OBS.
- Não depende de runtimes web ou frameworks pesados.

---

## 2. Arquitetura Base

O projeto é dividido em 4 camadas independentes. Uma camada nunca invade a responsabilidade da outra:

- `src/core/`: Estado da aplicação, configurações, controlador de gravação e canais de comunicação.
- `src/capture/`: Trait `ScreenCapturer` e implementações isoladas por sistema operacional (`windows.rs` com `Windows.Graphics.Capture`; `linux.rs` com `PipeWire`/`xdg-desktop-portal` e fallback X11).
- `src/encoder/`: Pipeline de saída (inicialmente enviando frames via `stdin` para o `ffmpeg` com detecção de encoder de hardware quando disponível).
- `src/ui/`: Telas Slint e ponte de eventos (envia comandos como "Iniciar/Parar" e recebe apenas status/cronômetro).

### Fluxo de Dados

`Captura (Thread A)` -> `Canal Limitado (Bounded Channel)` -> `Encoder/FFmpeg (Thread B)` -> `Arquivo .mkv`

---

## 3. Regras de Ouro da Codificação

Todo código escrito (por humanos ou agentes de IA) deve obedecer a estas leis:

1. **Zero `unwrap()` em produção:** Use `Result` com erros bem tipados (`thiserror` nos módulos internos e `anyhow` na borda). Se uma permissão falhar ou o monitor desconectar, a UI deve avisar o usuário sem dar crash.
2. **Isolamento total de SO:** Código específico de Windows ou Linux fica estritamente atrás de `traits` e compilação condicional (`#[cfg(target_os = "...")]`). Tipos nativos de SO nunca vazam para `core` ou `ui`.
3. **UI nunca trava:** Toda captura, I/O de disco e codificação roda em threads separadas. A thread da interface só desenha a tela e despacha comandos.
4. **Controle de memória (Backpressure):** Nunca use canais infinitos para transportar frames de vídeo. Use canal limitado (`bounded`); se o encoder atrasar, descarte o frame novo em vez de estourar a RAM do usuário.
5. **Encerramento limpo (Graceful Shutdown):** Parar uma gravação segue ordem obrigatória: parar captura -> fechar canal -> fechar `stdin` do FFmpeg -> aguardar o processo terminar (`wait()`) para selar o arquivo no disco.
6. **Dependências enxutas:** Toda crate nova no `Cargo.toml` precisa de justificativa clara. Não adicione biblioteca gigante para resolver problema simples.

---

## 4. Como o Processo de Codificação é Regido

### Ciclo de Desenvolvimento (Passo a Passo)

Nenhuma tarefa deve alterar o projeto inteiro de uma só vez. O fluxo obrigatório para cada funcionalidade é:

1. **Planejar:** Definir quais arquivos serão tocados e qual o contrato (`trait`/struct).
2. **Implementar pequeno:** Construir um módulo ou comportamento isolado por vez.
3. **Validar:** Rodar o portão de qualidade antes de avançar para a próxima etapa.

### Portão de Qualidade (Definition of Done)

Uma etapa só é considerada pronta quando passa sem erros em:

- `cargo fmt --check` (formatação padronizada)
- `cargo clippy -- -D warnings` (zero avisos de lint)
- `cargo check` e `cargo test` (compila e passa nos testes unitários da camada)

### Padrão de Commits e Comentários

- **Commits:** Usar padrão semântico (`feat:`, `fix:`, `refactor:`, `docs:`, `chore:`).
- **Comentários:** Não explique *o que* o código faz se o código já é claro; explique o *porquê* (especialmente peculiaridades de API do Windows, PipeWire, drivers ou flags do FFmpeg).
