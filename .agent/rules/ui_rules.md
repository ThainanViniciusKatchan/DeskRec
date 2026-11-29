# Regras de UI/UX Design (Slint Nativo)

## 1. Política Zero "Cara de IA" (Anti-Clichê)

É estritamente proibido incluir elementos típicos de interfaces geradas por IA:

- **Zero estética "SaaS/Neon":** Proibido gradientes roxo/azul, efeitos de brilho (*glow*), *glassmorphism* (vidro borrado), sombras exageradas ou bordas coloridas decorativas.
- **Zero emojis na interface:** Nunca use emojis (🎥, 🔴, ⚙️) como ícones. Use apenas ícones vetoriais SVG monocromáticos com espessura de traço uniforme (1.5px ou 2px).
- **Zero texto genérico ou empolgado:** Proibido frases como "Pronto para gravar algo incrível?", subtítulos motivacionais ou descrições óbvias. Ferramenta desktop usa microcopy seca e direta (`Monitor`, `FPS`, `Destino`, `Gravar`).
- **Zero "card dentro de card":** Não empilhe caixas com borda e sombra sem necessidade. Use espaçamento e divisores sutis de 1px para separar grupos.

## 2. Sistema Visual e Hierarquia (Desktop Produtivo)

- **Regra 60-30-10 de cores:**
  - `60%` fundo neutro (tema escuro fosco ou claro nativo, sem preto absoluto `#000000` nem branco estourado `#FFFFFF`).
  - `30%` superfícies de controle, bordas sutis e tipografia secundária.
  - `10%` cor de destaque funcional — reservada exclusivamente para a ação principal e para o estado **Gravando** (vermelho sóbrio).
- **Grid estrito de 4px/8px:** Todos os paddings, margens e espaçamentos devem ser múltiplos de 4 (`4px`, `8px`, `12px`, `16px`, `24px`). Proibido valores quebrados (`13px`, `17px`).
- **Raios de borda contidos:** Entre `4px` e `8px` no máximo (visual utilitário nativo, nunca pílulas exageradas estilo app mobile).
- **Alvos de clique desktop:** Botões e seletores devem ter altura entre `32px` e `36px`. Nem minúsculo para errar o clique, nem gigante roubando espaço.

## 3. Tipografia e Legibilidade

- **Fonte nativa do sistema:** Priorize a fonte padrão do SO para integração visual e performance.
- **Escala rígida (máximo 3 níveis):**
  - Rótulos/metadados (`12px`, cor secundária)
  - Corpo/controles (`13px`–`14px`, cor primária)
  - Destaque funcional/cronômetro (`18px`–`20px`, semibold)
- **Números monoespaçados obrigatórios:** Cronômetro (`00:12:45`), taxa de quadros e tamanho de arquivo devem usar fonte monoespaçada para o texto não ficar "tremendo" lateralmente a cada segundo.
- **Contraste WCAG AA mínimo:** `4.5:1` para textos e `3:1` para ícones, bordas de input e estados ativos.

## 4. Estados, Feedback e Fluxo de UX

- **Zero scroll na janela principal:** Todo controle essencial do MVP (monitor, FPS, pasta, status e botão Gravar/Parar) deve caber confortavelmente numa janela compacta sem barra de rolagem.
- **Todos os estados explícitos:** Todo elemento clicável deve implementar visualmente `default`, `hover`, `pressed`, `focus` (teclado) e `disabled`.
- **Prevenção de erro durante gravação:** Ao iniciar a gravação, seletores imutáveis (monitor, FPS, pasta de saída) devem entrar imediatamente em estado `disabled` com opacidade reduzida, deixando foco total no cronômetro e no botão **Parar**.
- **Feedback imediato e sóbrio:** Ao finalizar ou dar erro (ex: sem permissão ou FFmpeg ausente), exibir barra de status discreta dentro da própria janela com mensagem clara e acionável — sem pop-ups invasivos desnecessários.

## 5. Governança de Código Slint

- **Tokens centralizados obrigatórios:** Todas as cores, fontes, espaçamentos e bordas devem ficar em um único arquivo `ui/tokens.slint`. É proibido usar códigos hexadecimais ou medidas soltas espalhadas nos componentes.
- **Animações funcionais:** Máximo de `100ms`–`150ms` apenas para transições sutis de hover/estado. Proibido animações chamativas ou lentas.
