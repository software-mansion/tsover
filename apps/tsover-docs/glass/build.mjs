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
    const render = await glass.createRenderer(device, glass.shader);
    const images = {};
    for (const name of Object.keys(glass.symbols)) {
      const canvas = document.createElement('canvas');
      canvas.width = canvas.height = 768;
      render(canvas, name)(0);
      // Downsample the premultiplied glass edges before encoding the transparent image.
      const image = document.createElement('canvas');
      image.width = image.height = 384;
      const ctx = image.getContext('2d');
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
