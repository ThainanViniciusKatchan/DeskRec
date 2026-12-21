# Plano técnico de otimização — gravação simultânea horizontal e vertical

**Projeto:** DeskRec  
**Branch de referência:** `add_image`  
**Escopo:** captura simultânea em formato horizontal e vertical, composição D3D11, conversão NV12, envio ao FFmpeg e preview.

> Este documento é um plano de engenharia baseado na revisão do código da branch `add_image`. Ele diferencia o que já existe, o que está parcialmente resolvido e o que ainda vale implementar. Os ganhos indicados são hipóteses técnicas a validar por benchmark; não são promessas de FPS.

---

## 1. Objetivo

Gravar, ao mesmo tempo, duas saídas independentes:

- **Horizontal:** por exemplo, 1920×1080.
- **Vertical:** por exemplo, 1080×1920, com recorte, câmera/PiP ou composição própria.

O objetivo não é apenas aumentar o FPS. É reduzir:

1. Esperas da CPU pela GPU.
2. Bloqueios entre o callback do Windows Graphics Capture (WGC) e a thread que compõe os quadros.
3. Cópias de memória desnecessárias.
4. Alocações por quadro.
5. Trabalho de preview que compete com a gravação.
6. Jitter e perda de quadros quando o jogo ou aplicativo capturado está exigindo muito da máquina.

A prioridade deve ser manter a captura previsível e a gravação sincronizada, sem prejudicar o FPS do aplicativo que está sendo gravado.

---

## 2. Diagnóstico da arquitetura atual

O caminho principal da gravação simultânea é, de forma simplificada:

```text
Windows Graphics Capture (WGC)
          |
          v
Textura capturada (D3D11 / GPU)
          |
          v
Compositor D3D11 + Compute Shaders
          |
          +--------------------------+
          |                          |
          v                          v
Composição horizontal          Composição vertical
          |                          |
          v                          v
Conversão para NV12             Conversão para NV12
          |                          |
          v                          v
Readback GPU -> RAM             Readback GPU -> RAM
          |                          |
          v                          v
Pipe stdin do FFmpeg            Pipe stdin do FFmpeg
          |                          |
          v                          v
Arquivo horizontal             Arquivo vertical
```

O projeto já possui otimizações importantes: compositor D3D11/HLSL, saída NV12, conversão BT.709, anéis de staging/readback, prioridade de threads e redução da frequência do preview. Portanto, não se deve reimplementar essas partes sem antes medir o estado atual.

### 2.1 O que já está implementado

| Área | Situação observada | Consequência |
|---|---|---|
| Composição na GPU | Implementada em `src/capture/d3d11_gpu.rs` | Evita realizar toda a composição e conversão na CPU. |
| Saídas NV12 | Implementadas no caminho de gravação | Reduz o volume de dados transferidos em relação ao BGRA. |
| Conversão BT.709 | Implementada no shader e no caminho CPU/SIMD | Mantém a matriz de cor coerente com vídeo HD. |
| Readback assíncrono | Anel de staging e `DO_NOT_WAIT` implementados parcialmente | Reduz esperas, mas ainda existem caminhos de espera/fallback. |
| Prioridade de threads/processos | Pacer priorizado e FFmpeg software com prioridade inferior | Ajuda a reduzir disputa de CPU. |
| Reuso de buffers | Implementado parcialmente | Algumas rotas ainda podem alocar ou copiar por quadro. |
| Preview | Frequência limitada e staging próprio | Evita atualizar a interface em todo quadro, mas ainda pode competir com a captura. |

**Importante:** a presença de um anel de staging não significa que todo o caminho é não bloqueante. É necessário revisar todos os caminhos de `Map`, inclusive primeiro quadro, fallback e preview.

---

## 3. Otimizações prioritárias

## N1 — Tornar o readback D3D11 totalmente assíncrono

**Prioridade:** P0 — muito alta  
**Arquivos principais:**
- `src/capture/d3d11_gpu.rs`
- `src/capture/windows.rs`

### Problema

O resultado da composição é produzido na GPU, mas precisa chegar à RAM para ser enviado aos processos FFmpeg. Se a CPU chamar `Map` antes de a GPU terminar, ela pode ficar bloqueada esperando a conclusão do trabalho gráfico.

Mesmo com anel de staging e `D3D11_MAP_FLAG_DO_NOT_WAIT`, é preciso garantir que nenhum caminho frequente volte a usar `Map` bloqueante. Atenção especial a:

- Primeiro quadro, quando ainda não existe um quadro anterior pronto.
- Fallback quando `DO_NOT_WAIT` não é aceito.
- Reutilização de slots do anel ainda ocupados.
- Caminho separado de preview.

Se o readback bloquear enquanto o estado do compositor está protegido por `Mutex`, o callback do WGC pode ficar esperando esse mesmo lock. Isso aumenta a chance de atrasos e descarte de quadros capturados.

### Implementação recomendada

1. Manter um anel de **3 ou 4 texturas staging por saída** (horizontal e vertical).
2. No tick `N`, copiar a textura de saída para o próximo slot livre com `CopyResource`.
3. Consultar o slot de um tick anterior com `Map(D3D11_MAP_FLAG_DO_NOT_WAIT)`.
4. Se a GPU ainda não concluiu, não bloquear: manter o slot pendente e tentar novamente no próximo tick.
5. Associar a cada slot os metadados do quadro original: timestamp/PTS, dimensão, stride e índice de sequência.
6. Não sobrescrever um slot enquanto ele estiver pendente ou enquanto o consumidor ainda estiver lendo seus dados.
7. Fazer a cópia dos bytes mapeados para o buffer de saída e a entrega ao encoder fora do lock que protege o estado compartilhado do compositor, sempre respeitando a thread-safety do contexto D3D11.
8. No primeiro quadro, aguardar apenas se isso for indispensável para iniciar a gravação; preferencialmente, manter um estado explícito de “ainda não há quadro pronto”, sem bloquear o callback WGC.
9. No encerramento, drenar os slots pendentes com timeout controlado e registrar quantos quadros ficaram sem readback.

### Onde alterar

- Em `d3d11_gpu.rs`, concentrar a lógica de submissão, consulta de conclusão, `Map` não bloqueante e liberação dos slots em uma estrutura própria de readback.
- Em `windows.rs`, separar a etapa de render/submissão da etapa de coleta dos resultados. Evitar manter o `Mutex` do runtime durante operações que possam esperar.
- Manter a associação entre o PTS do quadro e o resultado NV12. Não atribuir ao quadro atrasado o timestamp do tick em que ele foi finalmente coletado.

### Ganho esperado

- Menos bloqueios entre GPU e CPU.
- Menor contenção no callback WGC.
- Menor probabilidade de perda de quadros em jogos ou aplicativos com GPU ocupada.
- Melhor estabilidade de frame pacing.

**Métrica:** duração de `render_gpu_tick`, tempo de `Map`, tempo aguardando o lock do runtime, quantidade de slots ainda pendentes e quadros descartados.

---

## N2 — Eliminar cópias desnecessárias no envio NV12 ao FFmpeg

**Prioridade:** P1 — alta  
**Arquivo principal:** `src/encoder/ffmpeg.rs`

### Problema

O caminho NV12 envia aproximadamente 1,5 byte por pixel. Em 1920×1080, isso representa cerca de **2,97 MiB por quadro**. A 60 FPS, cada saída movimenta aproximadamente **178 MiB/s**; duas saídas movimentam aproximadamente **356 MiB/s**, sem contar overhead e outras cópias.

Um `BufWriter` com capacidade de 8 MiB pode copiar um quadro NV12 inteiro para o buffer interno antes de enviá-lo ao pipe, porque o quadro cabe nessa capacidade. Essa cópia adicional não melhora necessariamente o throughput do pipe.

### Implementação recomendada

1. Criar um caminho de escrita específico para `PixelFormat::Nv12`.
2. Para NV12, testar escrita direta em `ChildStdin` com `write_all`, sem `BufWriter` grande.
3. Se a escrita direta gerar muitas chamadas pequenas ou reduzir o throughput, testar um buffer pequeno (por exemplo, 64 KiB) que faça bypass para escritas maiores que sua capacidade.
4. Não alterar o caminho BGRA sem medi-lo: a estratégia ótima pode ser diferente por formato.
5. Manter a escrita completa de cada quadro e tratar `BrokenPipe`/encerramento do FFmpeg corretamente.
6. Evitar intercalar bytes de quadros diferentes entre threads. Cada processo FFmpeg deve continuar recebendo quadros inteiros em ordem.

### Onde alterar

- Na criação do `FfmpegWriter`, selecionar o tipo de writer conforme `VideoSpec.format`.
- Na rotina que escreve o quadro, separar o caminho NV12 do caminho genérico.
- Preservar os testes de encerramento, erro de pipe e contagem de quadros.

### Ganho esperado

- Redução de uma cópia de memória por quadro no caminho NV12, caso o benchmark confirme o comportamento.
- Menor tráfego de memória e potencial redução de uso de CPU.
- Ganho provavelmente modesto em máquinas com encoder hardware, mas interessante em 1440p/4K e gravação dupla.

**Métrica:** CPU do processo, throughput de escrita, tempo de `write_all` por quadro e uso de memória.

---

## N3 — Completar o reuso de buffers e remover alocações por quadro

**Prioridade:** P1 — alta/média  
**Arquivos principais:**
- `src/capture/d3d11_gpu.rs`
- `src/capture/windows.rs`
- Módulo responsável por `PreviewBuffer`

### Problema

Mesmo quando o buffer NV12 é reaproveitado em parte do pipeline, ainda podem ocorrer alocações e cópias em rotas auxiliares. Um exemplo a verificar é a criação de um `Vec` novo para o preview a partir de um slice RGBA, além de `resize`/alocação quando o buffer retornado não tem o tamanho esperado.

Alocações frequentes aumentam a pressão no allocator e podem gerar picos de latência, especialmente com duas saídas e preview ativo.

### Implementação recomendada

1. Fazer o buffer NV12 ter capacidade e comprimento corretos antes do início da gravação.
2. Reutilizar os mesmos `Vec<u8>` por slot do anel; não criar `vec![0; tamanho]` em cada tick.
3. Para o preview, preferir uma API que copie para um buffer persistente já reservado, ou que aceite o slice mapeado durante o tempo de vida válido do mapeamento.
4. Não guardar referências ao staging mapeado depois de `Unmap`.
5. Se a API da interface exigir propriedade dos bytes, manter um pool de buffers de preview e devolver o buffer ao pool após consumo.
6. Evitar `to_vec()` por quadro quando for possível transferir ownership ou preencher um buffer reutilizável.
7. Instrumentar alocações e capacidade dos buffers em builds de benchmark.

### Onde alterar

- Revisar `Nv12OutputTarget::take_nv12_buf` e `readback_nv12` em `d3d11_gpu.rs`.
- Revisar a criação/atualização do preview em `windows.rs` e a implementação de `PreviewBuffer`.
- Centralizar tamanho e stride dos buffers para evitar redimensionamentos repetidos.

### Ganho esperado

- Menos trabalho do allocator.
- Menos picos de CPU e latência.
- Maior previsibilidade em gravações longas.

**Métrica:** alocações por segundo, bytes alocados por minuto, tempo de atualização do preview e tempo total do tick.

---

## N4 — Reduzir o custo do preview durante a gravação dupla

**Prioridade:** P2 — média  
**Arquivos principais:**
- `src/capture/d3d11_gpu.rs`
- `src/capture/windows.rs`
- Módulo de preview

### Problema

O preview não é o arquivo gravado: é apenas uma representação para a interface. Portanto, não deve disputar recursos com as duas saídas finais. Um readback extra de RGBA pode consumir banda PCIe/memória e tempo de GPU/CPU sem melhorar a qualidade do arquivo.

### Implementação recomendada

1. Definir uma taxa independente para preview: 15–20 FPS durante gravação dupla é um ponto inicial para teste.
2. Reduzir ainda mais a taxa quando a janela estiver minimizada ou em segundo plano, se o estado da janela estiver disponível de forma confiável.
3. Não iniciar novo trabalho de preview se o quadro anterior ainda não foi consumido.
4. Avaliar gerar o preview a partir de uma saída já produzida (por exemplo, NV12), em vez de executar um readback RGBA separado.
5. Se converter NV12 para RGBA na CPU, fazer isso em resolução reduzida e com buffer reutilizável.
6. Dar prioridade absoluta ao caminho de gravação; se houver pressão, descartar atualização de preview antes de descartar quadro de gravação.

### Onde alterar

- Em `windows.rs`, controlar a submissão/colheita do preview sem bloquear o caminho de captura.
- Em `d3d11_gpu.rs`, avaliar reaproveitar uma saída já existente ou reduzir o tamanho do readback.
- No módulo de preview, manter no máximo um quadro pendente e descartar quadros antigos não consumidos.

### Ganho esperado

- Menor uso de GPU, CPU e banda de memória.
- Menos contenção entre preview e gravação.
- Interface um pouco menos fluida em troca de gravação mais estável — ajuste configurável recomendado.

**Métrica:** FPS do preview, tempo de readback do preview, GPU 3D/Compute, CPU e quadros perdidos na gravação.

---

## N5 — Melhorar o filtro de redução de resolução para fontes 1440p/4K

**Prioridade:** P2 — média; foco em qualidade  
**Arquivo principal:** `src/capture/d3d11_gpu.rs`

### Problema

O shader utiliza amostragem linear (`D3D11_FILTER_MIN_MAG_MIP_LINEAR`). Em reduções grandes, como 4K para uma saída vertical 1080×1920, o filtro bilinear pode produzir aliasing, serrilhado e perda de detalhe fino.

Essa otimização é principalmente de qualidade visual. Não deve ser apresentada como ganho garantido de FPS.

### Implementação recomendada

1. Detectar a razão de redução entre origem e destino.
2. Manter bilinear para upscale e reduções pequenas.
3. Para reduções maiores (ponto inicial: razão superior a 1,5×), testar um filtro de área/box ou uma redução em duas etapas.
4. Comparar custo de shader, nitidez e aliasing com imagens de teste contendo texto, linhas finas e movimento.
5. Evitar amostragem NxN excessiva em um único dispatch. Se necessário, usar duas passagens de downscale.
6. Manter o filtro selecionável internamente por cenário, até a qualidade e o custo serem validados.

### Onde alterar

- Nos shaders HLSL de composição horizontal e vertical em `d3d11_gpu.rs`.
- Na configuração do sampler ou em uma etapa compute dedicada de downscale.
- Adicionar testes visuais/regressão para diferentes razões de escala.

### Ganho esperado

- Menos serrilhado e melhor preservação de detalhe em fontes 1440p/4K.
- Pode aumentar o custo de GPU; medir antes de tornar padrão.

**Métrica:** tempo de GPU por dispatch e comparação visual lado a lado em imagens estáticas e movimento.

---

## N6 — Avaliar zero-copy real entre D3D11 e encoder

**Prioridade:** P3 — estratégica; não iniciar antes de medir N1–N5  
**Arquivos principais:** arquitetura de captura e encoder; `src/encoder/ffmpeg.rs`

### Problema

Hoje a GPU produz NV12, mas o quadro é transferido para a RAM e enviado por pipe para um processo FFmpeg. O caminho envolve readback, memória do host e IPC. Em resoluções altas, isso pode se tornar um limite de throughput.

### Implementação recomendada

Investigar um caminho de encoder que aceite diretamente uma textura/recurso D3D11, sem readback para RAM. Possibilidades a estudar:

- FFmpeg como biblioteca com integração D3D11VA/AMF/NVENC/QSV, conforme hardware suportado.
- Media Foundation com encoder que aceite superfície D3D11.
- Interoperabilidade específica do fabricante, se houver justificativa.

Antes de implementar:

1. Verificar suporte real dos encoders e GPUs-alvo.
2. Definir uma abstração comum para encoder hardware e fallback por pipe.
3. Avaliar sincronização de fences/queries e propriedade dos recursos.
4. Planejar fallback para máquinas sem suporte compatível.
5. Confirmar se a nova dependência exige aprovação conforme as regras do repositório.

### Ganho esperado

Potencialmente elimina o readback e o tráfego dos pipes, reduzindo uso de CPU e memória. É a mudança de maior complexidade e risco; pode não valer a pena se N1–N5 já resolverem o gargalo.

---

## 4. Ordem de implementação recomendada

| Ordem | Item | Prioridade | Motivo |
|---:|---|---|---|
| 1 | N1 — readback totalmente assíncrono | P0 | Ataca bloqueios e risco de perda de quadros. |
| 2 | N2 — escrita NV12 sem cópia redundante | P1 | Reduz tráfego de memória em cada quadro das duas saídas. |
| 3 | N3 — buffers reutilizáveis | P1 | Reduz alocações e picos de latência. |
| 4 | N4 — preview menos invasivo | P2 | Libera recursos para a gravação. |
| 5 | N5 — downscale de melhor qualidade | P2 | Melhora imagem em fontes de alta resolução. |
| 6 | N6 — zero-copy até o encoder | P3 | Grande potencial, mas alta complexidade e dependência de hardware. |

Não implementar todas as mudanças em um único commit. Fazer uma otimização por vez, medir, validar e só então seguir para a próxima.

---

## 5. Ganhos de performance: o que esperar e como medir

Não é tecnicamente correto prometer um percentual fixo sem executar o projeto no hardware-alvo. Os ganhos dependem da resolução, FPS, GPU, encoder, jogo capturado, preview e configuração de qualidade.

| Otimização | Ganho provável | Onde o ganho aparece | Confiança antes do benchmark |
|---|---|---|---|
| Readback assíncrono | Redução de stalls e jitter; menos quadros perdidos | CPU/GPU/WGC | Alta para reduzir bloqueios; FPS final depende do gargalo |
| Escrita NV12 direta | Menos cópia de RAM por quadro | CPU/memória | Média |
| Reuso de buffers | Menos alocações e picos de latência | CPU/allocator | Alta para reduzir alocações; impacto total variável |
| Preview reduzido | Menor carga auxiliar | GPU/CPU/memória | Alta quando preview é gargalo |
| Filtro de downscale | Melhor qualidade visual; custo pode subir | GPU/qualidade | Alta para qualidade, não para performance |
| Zero-copy até encoder | Potencial redução grande de cópias e IPC | CPU/memória/latência | Baixa até protótipo e teste em hardware |

### Referência de volume NV12

Para dimensões pares, NV12 ocupa `largura × altura × 1,5` bytes por quadro.

| Resolução | Tamanho aproximado por quadro | Uma saída a 60 FPS | Duas saídas a 60 FPS |
|---|---:|---:|---:|
| 1920×1080 | 2,97 MiB | 178 MiB/s | 356 MiB/s |
| 2560×1440 | 5,27 MiB | 316 MiB/s | 633 MiB/s |
| 3840×2160 | 11,87 MiB | 712 MiB/s | 1.424 MiB/s |

Valores aproximados, usando MiB (1.048.576 bytes). São apenas o volume de quadros NV12; não incluem cópias intermediárias, preview, áudio ou overhead dos pipes.

---

## 6. Instrumentação obrigatória antes e depois

Criar métricas com `Instant`/contadores, sem logging síncrono por quadro em produção. Acumular amostras e emitir estatísticas a cada 1–5 segundos.

### Métricas por etapa

- Tempo de callback WGC e tempo esperando locks.
- Tempo de composição horizontal e vertical na GPU.
- Tempo entre `CopyResource` e conclusão do readback.
- Número de tentativas `DO_NOT_WAIT` que ainda não estavam prontas.
- Número de slots staging ocupados.
- Tempo de cópia do staging para RAM.
- Tempo de escrita de cada quadro no pipe FFmpeg.
- Quadros enviados, repetidos, descartados e escritos por saída.
- FPS real e intervalo entre PTS.
- Tempo de geração e atualização do preview.
- Alocações/recriações de buffers durante a gravação.

### Estatísticas a registrar

Para cada etapa, coletar média, p95 e p99. A média isolada esconde travamentos curtos que são perceptíveis no vídeo.

---

## 7. Plano de benchmark

Executar a mesma sequência de captura em cada versão: baseline, após N1, após N2 e assim por diante.

### Cenários mínimos

1. 1080p60 horizontal + vertical, encoder hardware.
2. 1440p60 horizontal + vertical, encoder hardware.
3. 4K como origem, com saída vertical recortada.
4. 1080p30 em máquina com GPU/CPU mais limitada.
5. Preview ativo e preview minimizado/desativado.
6. Fallback CPU, quando o compositor D3D11 não puder ser inicializado.

### Dados do ambiente

Registrar CPU, GPU, driver, RAM, versão do Windows, versão do FFmpeg, codec, encoder selecionado, resolução, FPS, bitrate e configuração do preview.

### Critérios de aprovação sugeridos

- Nenhuma regressão de sincronização entre as saídas.
- PTS monotônicos e duração final coerente.
- Nenhum aumento de quadros perdidos/repetidos.
- Redução mensurável de p95/p99 nas etapas que a otimização pretende melhorar.
- Uso de CPU/memória não pode aumentar de forma desproporcional.
- Arquivos reproduzíveis e com metadados de cor corretos.
- Fallback CPU continua funcional.

---

## 8. Testes e validação de qualidade

Antes de concluir cada item:

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --release
cargo build --release
```

Executar separadamente os testes de integração que dependem de dispositivos/captura do Windows, quando aplicável:

```powershell
cargo test --release --test synthetic --test windows_capture
```

Verificar os arquivos gerados com `ffprobe`, incluindo:

- Resolução e taxa de quadros.
- `pix_fmt`.
- `color_space`, `color_primaries`, `color_transfer` e `color_range`.
- Duração e quantidade de quadros das duas saídas.
- Sincronização de timestamps.

Também assistir aos vídeos completos. Testes unitários não detectam todos os problemas de tearing, stutter, frames repetidos, atraso de áudio ou artefatos de composição.

---

## 9. Cuidados de implementação

- Não remover o fallback CPU.
- Não bloquear o callback WGC para “garantir” que todo quadro seja processado.
- Não descartar quadros de gravação silenciosamente; contabilizar e expor a causa.
- Não alterar PTS para mascarar atraso do readback.
- Não reutilizar memória enquanto FFmpeg ou preview ainda a estiverem consumindo.
- Não reduzir a prioridade de processos de encoder hardware sem evidência de benefício.
- Não fazer logging pesado dentro de callbacks ou loops de alta frequência.
- Não introduzir dependências novas para o zero-copy sem aprovação e justificativa documentada.
- Preservar a compatibilidade com máquinas que não suportam o caminho D3D11 avançado.

---

## 10. Resultado esperado

Ao concluir as otimizações de prioridade alta e média, o DeskRec deve:

1. Manter o callback WGC livre de esperas longas causadas pelo readback.
2. Enviar NV12 ao FFmpeg com o mínimo possível de cópias.
3. Reutilizar buffers ao longo de toda a gravação.
4. Tratar o preview como tarefa secundária.
5. Manter a qualidade de downscale em fontes 1440p/4K.
6. Oferecer métricas para identificar se o próximo gargalo está na GPU, CPU, memória ou encoder.

A meta realista é **melhorar estabilidade, reduzir picos de latência e evitar que a gravação dupla prejudique o aplicativo capturado**. Um aumento de FPS só deve ser declarado quando medido em benchmarks repetíveis.
