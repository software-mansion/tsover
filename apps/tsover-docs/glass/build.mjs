import { mkdir, writeFile } from 'node:fs/promises';
import { build } from 'esbuild';
import { chromium } from 'playwright';
import typegpu from 'unplugin-typegpu/esbuild';

const bundle = await build({
  stdin: {
    contents: "export * from './glass/shader'; export * from './glass/renderer';",
    resolveDir: process.cwd(),
  },
  bundle: true,
  write: false,
  globalName: 'glass',
  plugins: [typegpu({})],
});

const browser = await chromium.launch({
  args: [
    '--enable-unsafe-webgpu',
    '--use-webgpu-adapter=swiftshader',
    '--use-angle=swiftshader',
    '--enable-unsafe-swiftshader',
  ],
});
try {
  const page = await browser.newPage();
  page.on('pageerror', (error) => console.error(error));
  // WebGPU requires a secure context. All requests stay in-process.
  await page.route('**/*', (route) =>
    route.fulfill({ contentType: 'text/html', body: '<!doctype html>' }),
  );
  await page.goto('http://localhost/');
  await page.addScriptTag({ content: bundle.outputFiles[0].text });
  const result = await page.evaluate(async () => {
    const adapter = await navigator.gpu?.requestAdapter();
    if (adapter?.info.architecture !== 'swiftshader')
      throw new Error(`Expected SwiftShader, got ${adapter?.info.architecture ?? 'no adapter'}`);
    const device = await adapter.requestDevice();
    // Headless Chromium can present a blank WebGPU canvas on Linux. Read the
    // render target directly, so encoding never depends on the compositor.
    const size = 768;
    const format = 'rgba8unorm';
    const draw = await glass.createDraw(device, glass.shader, format);
    const texture = device.createTexture({
      size: [size, size],
      format,
      usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC,
    });
    const view = texture.createView();
    const readback = device.createBuffer({
      size: size * size * 4,
      usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
    });
    const canvas = new OffscreenCanvas(size, size);
    const source = canvas.getContext('2d');
    const frame = source.createImageData(size, size);
    const images = {};
    for (const name of Object.keys(glass.symbols)) {
      draw(view, name, 0);
      const encoder = device.createCommandEncoder();
      encoder.copyTextureToBuffer({ texture }, { buffer: readback, bytesPerRow: size * 4 }, [
        size,
        size,
      ]);
      device.queue.submit([encoder.finish()]);
      await readback.mapAsync(GPUMapMode.READ);
      frame.data.set(new Uint8Array(readback.getMappedRange()));
      readback.unmap();
      source.putImageData(frame, 0, 0);
      // Downsample the premultiplied glass edges before encoding the transparent image.
      const image = document.createElement('canvas');
      image.width = image.height = size / 2;
      const ctx = image.getContext('2d', { willReadFrequently: true });
      ctx.drawImage(canvas, 0, 0, image.width, image.height);
      const pixels = ctx.getImageData(0, 0, image.width, image.height).data;
      if (!pixels.some((value, i) => i % 4 === 3 && value > 0)) {
        throw new Error(`Empty SwiftShader render for ${name}`);
      }
      images[name] = image.toDataURL('image/webp', 0.96).split(',')[1];
    }
    device.destroy();
    return { shader: glass.shader, images };
  });
  const { shader, images } = result;
  await mkdir('public/glass', { recursive: true });
  await writeFile('public/glass/shader.wgsl', shader);
  for (const [name, image] of Object.entries(images)) {
    await writeFile(`public/glass/${name}.webp`, Buffer.from(image, 'base64'));
  }
  console.log(`Rendered ${Object.keys(images).length} glass symbols with SwiftShader`);
} finally {
  await browser.close();
}
