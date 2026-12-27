# GigaAM v4 speech model

Soufflé does not ship this model. The app downloads it from Hugging Face when
the user chooses it. The authors of GigaAM did not make, review or endorse the
converted files or this app.

- Weights: GigaAM v4, <https://huggingface.co/ai-sage/GigaAM-v4>, revision
  `180301a192bb45bc2b2ca122e0d4aab24ffe7a96`.
- Files used by the app:
  <https://huggingface.co/damgoe/gigaam-v4-streaming-onnx-int8>, revision
  `c7db75832de7ca690a6e643b9cd1757db56040ce`.
- Changes: exported from safetensors to ONNX in streaming mode, only the head
  that writes punctuation kept, encoder weights reduced to 8 bits. No training.
- The first version of the app's engine for this model was written by
  MaxSiominDev, <https://github.com/MaxSiominDev/souffle>.

## License

MIT License

Copyright (c) 2026 Giga

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
