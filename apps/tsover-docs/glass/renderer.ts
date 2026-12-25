import {
  clock,
  frames,
  history,
  memo,
  pipelines,
  taa,
  targets,
  type Frame,
  type FloatTexture,
} from '@typegpu/kit';
import { common, d, tgpu, type TgpuRoot } from 'typegpu';
import { mat4 } from 'wgpu-matrix';
import { Config, config, glassFragment, composite, resolved } from './shader';
import type { OperandName, OperatorName } from '../lib/chapters';

const coral = d.vec3f(0.08, 9.5, 7.6);
const blue = d.vec3f(6.6, 2.45, 0.08);
const pink = d.vec3f(0.15, 5.2, 1.45);

// Geometry, absorption and initial studio pose. The same pose seeds the image and live canvas.
export const symbols = {
  block: [2, blue, -0.75, -0.16, 0.72],
  torus: [1, coral, -0.68, -0.3, 0],
  plus: [0, pink, -0.45, -0.45, 0.18],
  minus: [3, coral, -0.45, -0.38, 0.11],
  times: [0, coral, -0.54, -0.26, 0.88],
  bar: [3, pink, -0.53, -0.28, 0.48],
  slash: [3, blue, -0.35, -0.25, 1.05],
} as const satisfies Record<
  OperandName | OperatorName,
  readonly [number, d.v3f, number, number, number]
>;

type SymbolName = keyof typeof symbols;

function sampled<F extends GPUTextureFormat>(format: F): { format: F; sampled: true } {
  return { format, sampled: true };
}

async function createSymbol(root: TgpuRoot, target: HTMLCanvasElement | GPUTexture) {
  const live = target instanceof HTMLCanvasElement;
  const format = live ? navigator.gpu.getPreferredCanvasFormat() : target.format;
  const output = live
    ? root.configureContext({ canvas: target, format, alphaMode: 'premultiplied' })
    : target.createView();
  const screen = targets.create(root, target, {
    color: targets.HDR,
    coverage: sampled('r8unorm'),
    motion: sampled('rg16float'),
    depth: targets.DEPTH,
  });
  screen.fit();
  // Kit resolves RGB, replacing alpha. Resolve coverage at the same jitter
  // and motion so the transparent canvas works against either page theme.
  const { motion, depth } = screen;
  const resolve = (source: targets.Rendered) => taa.create(root, { source, motion, depth });
  const colorAA = resolve(screen.color);
  const coverageAA = resolve(screen.coverage);
  const pose = history.create(root, Config, { usage: 'uniform' });
  const model = d.mat4x4f();
  const scene = root.with(config, pose.reading).createRenderPipeline({
    vertex: common.fullScreenTriangle,
    fragment: glassFragment(colorAA),
    targets: {
      color: { format: screen.color.format },
      coverage: { format: screen.coverage.format },
      motion: { format: motion.format },
    },
    depthStencil: { format: depth.format, depthWriteEnabled: true, depthCompare: 'always' },
  });
  const final = root.createRenderPipeline({
    vertex: common.fullScreenTriangle,
    fragment: composite(live),
    targets: { format },
  });
  const textures = memo((color: FloatTexture, coverage: FloatTexture) =>
    root.createBindGroup(resolved, { color, coverage }),
  );
  await pipelines.compile([scene, colorAA, coverageAA, final]);

  return (frame: Frame, name: SymbolName, time: number, turn: d.v3f) => {
    const [shape, absorption, tilt, yaw, roll] = symbols[name];
    mat4.rotationX(tilt + 0.15 * Math.sin(time * 0.55) + turn.x, model);
    mat4.rotateY(model, yaw + 0.25 * Math.sin(time * 0.43) + turn.y, model);
    mat4.rotateZ(model, roll + 0.09 * Math.sin(time * 0.37) + turn.z, model);
    pose.write({ model, absorption, shape });
    pose.record(frame);

    scene
      .with(frame.encoder)
      .withColorAttachment({
        color: { view: screen.color.view },
        coverage: { view: screen.coverage.view },
        motion: { view: motion.view },
      })
      .withDepthStencilAttachment({ view: depth.view })
      .draw(3);
    // Give each sample a fair share while the history fills. Otherwise the
    // unjittered first frame still dominates the eight-sample still image.
    if (frame.index <= Math.ceil(1 / taa.defaults.blend)) {
      const blend = Math.max(taa.defaults.blend, 1 / (frame.index + 1));
      colorAA.settings.patch({ blend });
      coverageAA.settings.patch({ blend });
    }
    colorAA.record(frame);
    coverageAA.record(frame);
    final
      .with(frame.encoder)
      .with(textures(colorAA.output, coverageAA.output))
      .withColorAttachment({ view: output })
      .draw(3);
  };
}

function createWiggle(canvas: HTMLCanvasElement, operator: boolean) {
  const spring = clock.spring({ value: d.vec3f(), stiffness: operator ? 360 : 260, damping: 14 });
  const goal = d.vec3f();

  return (pointer: d.v2f | undefined, dt: number) => {
    goal.x = goal.y = goal.z = 0;
    if (pointer) {
      const { left, top, width, height } = canvas.getBoundingClientRect();
      if (width && height) {
        // Measure in symbol widths so the same gesture works in a narrow header.
        const x = (pointer.x - left) / width - 0.5;
        const y = (pointer.y - top) / height - 0.5;
        const weight = Math.exp(-2.2 * (x * x + y * y));
        goal.x = 0.65 * y * weight;
        goal.y = 0.8 * x * weight;
        goal.z = (operator ? -0.14 : 0.1) * weight;
      }
    }
    return spring.step(goal, dt);
  };
}

export async function createAnimation(
  device: GPUDevice,
  art: HTMLElement,
  names: SymbolName[],
  onError: () => void,
) {
  const root = tgpu.initFromDevice({ device });
  let pointer: d.v2f | undefined;
  function track(event: PointerEvent) {
    if (event.pointerType !== 'mouse') return;
    pointer ??= d.vec2f();
    pointer.x = event.clientX;
    pointer.y = event.clientY;
  }
  function release() {
    pointer = undefined;
  }

  const speed = [0.85, 1, -0.75];
  const draws = await Promise.all(
    Array.from(art.querySelectorAll('canvas'), async (canvas, index) => {
      const draw = await createSymbol(root, canvas);
      const wiggle = createWiggle(canvas, index === 1);
      return (frame: Frame) =>
        draw(frame, names[index]!, frame.time * speed[index]!, wiggle(pointer, frame.dt));
    }),
  );
  const loop = frames.create(root, (frame) => {
    for (const draw of draws) draw(frame);
    if (frame.index >= 2 && !art.hasAttribute('data-live')) {
      frame.afterSubmit(() => art.setAttribute('data-live', ''));
    }
  });
  let animation: frames.Animation | undefined;
  return {
    play() {
      window.addEventListener('pointermove', track);
      window.addEventListener('blur', release);
      document.documentElement.addEventListener('pointerleave', release);
      animation ??= frames.animate(loop, { maxRate: () => 30, onError });
    },
    pause() {
      window.removeEventListener('pointermove', track);
      window.removeEventListener('blur', release);
      document.documentElement.removeEventListener('pointerleave', release);
      release();
      animation?.destroy();
      animation = undefined;
      art.removeAttribute('data-live');
    },
    destroy() {
      this.pause();
      loop.destroy();
      root.destroy();
    },
  };
}

export async function drawStill(device: GPUDevice, texture: GPUTexture, name: SymbolName) {
  const root = tgpu.initFromDevice({ device });
  try {
    const draw = await createSymbol(root, texture);
    const still = d.vec3f();
    const loop = frames.create(root, (frame) => draw(frame, name, 0, still));
    // Keep the pose fixed through an entire eight-phase Kit jitter cycle.
    for (let i = 0; i <= 8; i++) loop.run(0);
    loop.destroy();
  } finally {
    root.destroy();
  }
}
