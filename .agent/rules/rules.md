# Regras do Projeto
---
trigger: always_on
---

# Regras do projeto

## Padrões de código e arquitetura.

- Nunca crie uma classe, função ou arquivo que já exista.
- Seguir os padrões de escrita já criados, e sempre manter o código organizado.
- Evitar adicionar comentários que não são explicitamente necessários.
- Arquitetura: Clean Architecture / Princípios SOLID.

## Comandos

- Nunca rode comandos destrutivos sem minha aprovação.
- Caso seja necessário realizar testes automatizados, realize somente quando aprovado.
- Nunca realize mudanças nas branchs remotas sem minha permissão.
- Ao rodar qualquer comando git que não seja somente de leitura, solicite minha permissão.

## Planejamento

- Sempre crie um plano para que possa ser aprovado.
- Quero que esse plano seja explicito em cada mudanças, demonstrando as motivações para as mudanças.
- Se caso uma mudança for destrutiva, severa ou precisar modificar drasticamente o projeto marque essa linha como atenção.
- Caso a mudanças seja muito complexa, grande ou envolva muitas mudanças, realize uma lista de implementação por etapas.

### IMPORTANTE!:

- O agente sempre deve seguir todos os pedidos de forma restrita.

- não deve mexer em nada mais além do que foi solicitado.

- caso encontre algo que seja relacionado a solicitação e não foi mencionado pelo usuário deve incerir no plano para que possa ser avaliado.

- Se a mudança envolver UI\Gui o agente deve utilizar a função de HotReload caso esteja disponível para validar se a mudança reflete exatamente o que foi solicitado.

- Caso seja necessário alterar mais arquivos do que o usuário solicitou, o agente deve descrever essas mudanças de forma explicita no plano.

- Após cada mudança altere a versão no Cargo.toml da raiz do projeto, a versão deve depender da mudança realizada, por exemplo, uma correção de bug é minor, implementação pequena patch e grande mudança ou lançamento major.

- Nenhum mudança deve ser realizada sem que o plano seja aprovado!.



## Stack e Dependências

- **Rust puro e nativo:** Proibido usar WebView, Tauri, Electron, HTML, CSS ou JavaScript.
- **GUI:** Usar apenas **Slint**. Nenhuma lógica de gravação ou sistema de arquivos pode morar nos arquivos `.slint` ou nos callbacks da UI.
- **Crates enxutas:** Proibido adicionar novas dependências no `Cargo.toml` sem justificativa técnica e aprovação prévia.

## Arquitetura e Multiplataforma

- **Isolamento de SO:** Código específico de Windows ou Linux fica restrito a `src/capture/windows.rs` e `src/capture/linux.rs` via `#[cfg(target_os = "...")]`.
- **Zero vazamento:** Tipos nativos de sistema operacional (handles do Windows, structs do PipeWire/X11) não podem atravessar para `src/core/` ou `src/ui/`.
- **Contratos primeiro:** Toda integração entre captura, encoder e UI deve passar por `traits` e structs de dados próprias do projeto.

## Performance, Memória e Vídeo

- **Thread da UI sagrada:** Proibido executar I/O de disco, chamadas de captura ou processos externos na thread principal da interface.
- **Sem filas infinitas:** O transporte de frames entre captura e encoder deve usar exclusivamente canal limitado (`bounded channel`). Se lotar, descarte o frame novo — nunca estoure a RAM.
- **Formato seguro:** Toda gravação deve sair em contêiner resiliente (`.mkv` por padrão) para não corromper o arquivo se houver crash ou queda de energia.
- **Fechamento limpo obrigatório:** Ao parar a gravação, sempre interromper a captura, fechar o canal, fechar o `stdin` do `ffmpeg` e aguardar `wait()` finalizar antes de liberar o botão na UI.

## Erros e Código Seguro

- **Zero `unwrap()` e `expect()` em produção:** Permitidos apenas em testes (`#[cfg(test)]`). No restante do app, propague erros com `Result`, usando `thiserror` nos módulos internos e `anyhow` na borda.
- **Falha amigável:** Erros de permissão, monitor desconectado ou ausência do `ffmpeg` devem retornar mensagem clara para a interface — nunca derrubar o programa (`panic!`).
- **Uso de `unsafe`:** Evitar ao máximo. Quando inevitável (FFI/APIs de sistema), isolar na menor função possível e adicionar um comentário `// SAFETY:` explicando por que é seguro.

## Qualidade, Git e Conduta de IA

- **Portão obrigatório:** Nenhuma alteração está pronta sem passar limpa em:
  1. `cargo fmt --check`
  2. `cargo clippy -- -D warnings`
  3. `cargo check` e `cargo test`
- **Commits semânticos:** Usar apenas `feat:`, `fix:`, `refactor:`, `docs:`, `test:` ou `chore:`.
- **Sem passo maior que a perna (Regra para IA):** Alterar apenas um módulo ou responsabilidade por vez. Nunca inventar versões de crates nem reescrever arquivos inteiros fora do escopo pedido.
