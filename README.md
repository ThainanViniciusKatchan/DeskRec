# DeskRec

```
<p align="center">
  <a href="https://feitonobrasil.dev.br"><img src="https://selo.feitonobrasil.dev.br/pt-br/branco/1x.svg" alt="Feito no Brasil" height="56"></a>
</p>
```

O DeskRec é um gravador de tela nativo feito em Rust com interface em Slint. A ideia do projeto é entregar um programa leve, rápido de abrir e direto ao ponto, sem navegador embutido e sem consumir memória à toa.

Atualmente ele funciona no Windows. O suporte ao Linux já tem base preparada no projeto, mas a captura nessa plataforma ainda não foi finalizada.

## Telas do programa

### Tela inicial

Pré-visualização ao vivo, seleção rápida entre os layouts salvos, cronômetro e botão para iniciar ou parar a gravação.

![Tela inicial do DeskRec](docs/screenshots/tela-inicial.png)

### Editor de layout — Vídeo e câmera sobreposta

Escolha entre gravar a tela inteira, uma janela específica ou a webcam, além da opção de colocar a câmera por cima da gravação (picture-in-picture) escolhendo o canto, o tamanho e a margem.

![Configuração de vídeo e câmera sobreposta](docs/screenshots/editor-video.png)

### Editor de layout — Áudio

Gravação do microfone, do áudio do computador ou dos dois ao mesmo tempo, com controle de volume individual para cada fonte.

![Configuração de áudio](docs/screenshots/editor-audio.png)

### Editor de layout — Codificação

Escolha da taxa de quadros (30 ou 60 fps), formato do arquivo (MKV ou MP4), codec de vídeo (H.264 ou H.265) e proteção contra atraso entre áudio e vídeo.

![Configuração de codificação](docs/screenshots/editor-codificacao.png)

### Configurações gerais — Ambiente ao gravar

Opções para limpar a tela automaticamente enquanto grava, mantendo apenas o que você quiser visível e restaurando tudo quando a gravação termina.

![Configuração de ambiente ao gravar](docs/screenshots/geral-ambiente.png)

### Controle flutuante

Barra compacta para acompanhar o tempo, trocar de layout durante a gravação e encerrar o vídeo. Ela fica visível para você na tela, mas não aparece no vídeo gravado.

![Widget flutuante durante a gravação](docs/screenshots/widget-flutuante.png)

## O que o programa faz

- **Gravação de tela, janela ou webcam:** captura qualquer monitor, uma janela aberta ou diretamente a imagem da câmera.
- **Câmera sobreposta (PiP):** mostra a webcam em um dos cantos enquanto você grava a tela ou uma janela, com ajuste de tamanho e margem.
- **Pré-visualização ao vivo:** exibe o que está sendo capturado tanto antes quanto durante a gravação.
- **Layouts prontos para usar:** salva combinações completas de vídeo, câmera, áudio e qualidade. Você pode criar, duplicar, excluir e trocar de layout até no meio da gravação sem interromper o vídeo.
- **Atalhos globais de teclado:** permite mudar de layout mesmo quando você estiver dentro de outro aplicativo ou jogo.
- **Captura de áudio flexível:** grava microfone, som do sistema ou ambos, com volume ajustável de 0% a 400%, ajuste fino de sincronia em milissegundos e opção de salvar em arquivos `.m4a` separados ou já misturados no vídeo final.
- **Qualidade e segurança no arquivo:** grava em 30 ou 60 fps, nos formatos MKV ou MP4 e nos codecs H.264 ou H.265. Quando o computador tem placa de vídeo compatível (NVIDIA NVENC, Intel QSV ou AMD AMF), a codificação usa aceleração por hardware automaticamente; caso contrário, usa o processador. Também conta com descarte de quadros atrasados para evitar áudio dessincronizado se o PC ficar sobrecarregado.
- **Ambiente limpo durante a gravação:** oculta ícones da área de trabalho (com pesquisa e opção de manter exceções visíveis em lista ou grade), esconde a barra de tarefas em todos os monitores e ativa o modo Não Perturbe do Windows, devolvendo tudo ao normal ao parar.
- **Widget flutuante e bandeja do sistema:** barra discreta para controlar a gravação sem aparecer no vídeo, além de ícone na bandeja do Windows para deixar o programa em segundo plano e iniciar, parar ou trocar de layout rapidamente.
- **Organização automática dos arquivos:** salva na pasta escolhida (por padrão em `Videos/DeskRec`) usando data e hora no nome para nunca sobrescrever uma gravação anterior. As configurações ficam salvas automaticamente em arquivo JSON.

## Tecnologias usadas

- **Rust:** linguagem principal do projeto.
- **Slint:** responsável por toda a interface gráfica nativa, pelo widget flutuante e pelo ícone da bandeja do sistema, sem usar WebView ou Electron.
- **FFmpeg:** usado para codificar o vídeo (H.264 e H.265 via placa de vídeo ou CPU), capturar a webcam via DirectShow, gravar o áudio em AAC e juntar as faixas quando necessário.
- **Windows.Graphics.Capture (`windows-capture`):** captura de monitores e janelas no Windows.
- **CPAL (WASAPI):** captura do microfone e do som que está tocando no sistema.
- **APIs nativas do Windows (`windows-sys` e `raw-window-handle`):** registro de atalhos globais, exclusão do widget flutuante da captura de tela, ocultação dos ícones da área de trabalho, barra de tarefas e notificações.
- **crossbeam-channel:** comunicação entre a captura e a gravação em segundo plano sem travar a tela ou encher a memória.
- **rfd e dirs:** seletor nativo de pastas e descoberta dos diretórios padrão do sistema.
- **serde e serde_json:** leitura e salvamento dos layouts e preferências em JSON.
- **WiX (`cargo-wix`):** empacotamento do instalador `.msi` para Windows.

No `Cargo.toml` também já existem dependências preparadas para a futura versão de Linux (`ashpd`, `pipewire`, `x11rb` e `tokio`), mas o backend de captura para Linux ainda está pendente.

## Requisitos e como rodar

Para usar ou compilar o projeto no Windows, você precisa ter o **FFmpeg** instalado e disponível no `PATH` do sistema.

Se quiser compilar e rodar a partir do código-fonte (requer Rust 1.95 ou superior):

```powershell
cargo run --release
```

## Licença

Este projeto usa a licença AGPL-3.0. Veja os detalhes no arquivo [LICENSE](LICENSE).
