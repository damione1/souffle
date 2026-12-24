# Parakeet speech models

Soufflé does not ship these models. The app downloads the one the user chooses
from Hugging Face. Both are under the Creative Commons Attribution 4.0
International licence (CC BY 4.0),
<https://creativecommons.org/licenses/by/4.0/>. Neither Moondream nor NVIDIA
made, reviewed or endorsed the converted files or this app.

## Parakeet Ultra

- Weights: Parakeet Ultra by Moondream,
  <https://huggingface.co/moondream/parakeet-ultra>, revision
  `73175eb7aeb0d82f1e2a6b53b3aabc10a90bcd0b`.
- Based on: parakeet-tdt-0.6b-v3 by NVIDIA,
  <https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3>.
- Files used by the app: <https://huggingface.co/damgoe/parakeet-ultra-onnx-int8>,
  revision `3e80cb29da4443dcbbf81fb7c747ac288d9a69ef`.
- Changes: converted from safetensors to ONNX, small voice activity head
  removed, weights reduced to 8 bits. No training.

## Parakeet TDT 0.6B v3

- Weights: parakeet-tdt-0.6b-v3 by NVIDIA,
  <https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3>.
- Files used by the app: the ONNX conversion of
  <https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx>, reduced to
  8 bits by its author.
