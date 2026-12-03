// Microphone audio to 16 kHz mono 16-bit PCM for dictation (docs/specs/speech.md).
// Averages each output sample's span of input samples: a box low-pass that
// is plenty for speech and keeps the recognizer free of any codec.
class Pcm16k extends AudioWorkletProcessor {
  constructor() {
    super();
    this.ratio = sampleRate / 16000;
    this.position = 0;
    this.sum = 0;
    this.count = 0;
    this.chunk = new Int16Array(1600);
    this.length = 0;
    this.port.onmessage = (event) => {
      if (event.data === "flush") {
        this.send();
        this.port.postMessage("flushed");
      }
    };
  }
  send() {
    if (!this.length) return;
    const out = this.chunk.slice(0, this.length);
    this.port.postMessage(out.buffer, [out.buffer]);
    this.length = 0;
  }
  process(inputs) {
    const channel = inputs[0] && inputs[0][0];
    if (!channel) return true;
    for (let i = 0; i < channel.length; i++) {
      this.sum += channel[i];
      this.count++;
      this.position++;
      if (this.position >= this.ratio) {
        this.position -= this.ratio;
        const v = Math.max(-1, Math.min(1, this.sum / this.count));
        this.sum = 0;
        this.count = 0;
        this.chunk[this.length++] = v < 0 ? v * 32768 : v * 32767;
        if (this.length === this.chunk.length) this.send();
      }
    }
    return true;
  }
}
registerProcessor("pcm-16k", Pcm16k);
