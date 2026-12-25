import { mkdir, writeFile } from 'node:fs/promises';
import { build } from 'esbuild';
import { chromium } from 'playwright';
import typegpu from 'unplugin-typegpu/esbuild';

const bundle = await build({
  entryPoints: ['glass/renderer.ts'],
  format: 'esm',
  minify: true,
  target: 'es2022',
  bundle: true,
  write: false,
  plugins: [typegpu({})],
});

const renderer = bundle.outputFiles[0].text;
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
    route.request().url().endsWith('/renderer.js')
      ? route.fulfill({ contentType: 'text/javascript', body: renderer })
      : route.fulfill({ contentType: 'text/html', body: '<!doctype html>' }),
  );
  await page.goto('http://localhost/');
  const images = await page.evaluate(async () => {
    const glass = await import('/renderer.js');
    const adapter = await navigator.gpu?.requestAdapter();
    if (adapter?.info.architecture !== 'swiftshader')
      throw new Error(`Expected SwiftShader, got ${adapter?.info.architecture ?? 'no adapter'}`);
    const device = await adapter.requestDevice();
    // Headless Chromium can present a blank WebGPU canvas on Linux. Read the
    // render target directly, so encoding never depends on the compositor.
    const size = 384;
    const format = 'rgba8unorm';
    const texture = device.createTexture({
      size: [size, size],
      format,
      usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC,
    });
    const readback = device.createBuffer({
      size: size * size * 4,
      usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
    });
    const image = document.createElement('canvas');
    image.width = image.height = size;
    const ctx = image.getContext('2d', { willReadFrequently: true });
    const frame = ctx.createImageData(size, size);
    const encoded = {};
    for (const name of Object.keys(glass.symbols)) {
      await glass.drawStill(device, texture, name);
      const encoder = device.createCommandEncoder();
      encoder.copyTextureToBuffer({ texture }, { buffer: readback, bytesPerRow: size * 4 }, [
        size,
        size,
      ]);
      device.queue.submit([encoder.finish()]);
      await readback.mapAsync(GPUMapMode.READ);
      frame.data.set(new Uint8Array(readback.getMappedRange()));
      readback.unmap();
      ctx.putImageData(frame, 0, 0);
      if (!frame.data.some((value, i) => i % 4 === 3 && value > 0 && value < 255)) {
        throw new Error(`Missing antialiased edges in SwiftShader render for ${name}`);
      }
      encoded[name] = image.toDataURL('image/webp', 0.96).split(',')[1];
    }
    device.destroy();
    return encoded;
  });
  await mkdir('public/glass', { recursive: true });
  await writeFile('public/glass/renderer.js', renderer);
  for (const [name, image] of Object.entries(images)) {
    await writeFile(`public/glass/${name}.webp`, Buffer.from(image, 'base64'));
  }
  console.log(`Rendered ${Object.keys(images).length} glass symbols with SwiftShader`);
} finally {
  await browser.close();
}
