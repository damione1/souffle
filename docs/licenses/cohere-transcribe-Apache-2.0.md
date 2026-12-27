# Cohere speech model

Soufflé does not ship this model. The app downloads it from Hugging Face when
the user chooses it. It is under the Apache License 2.0,
<https://www.apache.org/licenses/LICENSE-2.0>. Cohere did not make, review or
endorse the converted files or this app.

## Cohere Transcribe 2.0 Nano

- Weights: cohere-transcribe-2.0-nano by Cohere and Cohere Labs,
  <https://huggingface.co/CohereLabs/cohere-transcribe-2.0-nano>, revision
  `d99838e261282b5198596c33d7a106ca66230ff0`.
- Files used by the app:
  <https://huggingface.co/damgoe/cohere-transcribe-2.0-nano-onnx-int8>, revision
  `c34bf692ae11a1c134899d7ebecf25485557eff1`, with the licence text and the
  conversion scripts.
- Changes: converted from safetensors to ONNX, convolutions of width 1 in the
  encoder written as matrix products, weights reduced to 8 bits. No training.
