# Modelos de Segmentação (MediaPipe Selfie Segmentation)

Os dois modelos incluídos nesta pasta são embutidos no binário do DeskRec em tempo de compilação (`include_bytes!`), sem exigir downloads em runtime.

| Arquivo | Entrada (`pixel_values`) | Saída (`alphas`) | Uso | SHA-256 |
| --- | --- | --- | --- | --- |
| `selfie_segmenter_square.onnx` | `1 × 3 × 256 × 256` (RGB `0.0..=1.0`) | `1 × 1 × 256 × 256` (`0.0` fundo, `1.0` pessoa) | Nível completo (`Full`) | `3241ac4ad8aa35bdaf33946776db29f7c283a413aa0b0dacb9483594b4531aad` |
| `selfie_segmenter_landscape.onnx` | `1 × 3 × 144 × 256` (RGB `0.0..=1.0`) | `1 × 1 × 144 × 256` (`0.0` fundo, `1.0` pessoa) | Nível leve (`Light`) | `7a0adcfdb1715d3b0ff0f61486d8a181c33f4a208343a5abfccbc6540e872d24` |

## Origem e Licença

- **Modelos originais:** **MediaPipe Selfie Segmenter** do Google (autores Tingbo Hou, Siargey Pisarchyk e Karthik Raveendran), sob a **Apache License 2.0**.
  - Repositório MediaPipe: https://github.com/google-ai-edge/mediapipe/tree/master/mediapipe/modules/selfie_segmentation
  - Model Card: https://storage.googleapis.com/mediapipe-assets/Model%20Card%20MediaPipe%20Selfie%20Segmentation.pdf
- **Conversões ONNX:** publicadas pela ONNX Community sob **Apache License 2.0** e adotadas no projeto **Mumcord/bgmatte** (licenciado sob `MIT OR Apache-2.0`), que serve de base para o pipeline de refinamento de bordas e suavização temporal no DeskRec:
  - Projeto base: https://github.com/Mumcord/bgmatte
  - Square ONNX: https://huggingface.co/onnx-community/mediapipe_selfie_segmentation
  - Landscape ONNX: https://huggingface.co/onnx-community/mediapipe_selfie_segmentation_landscape
