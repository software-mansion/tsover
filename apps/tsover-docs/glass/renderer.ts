import { mat4 } from 'wgpu-matrix';
import type { OperandName, OperatorName } from '../lib/chapters';

const coral = [0.08, 9.5, 7.6];
const blue = [6.6, 2.45, 0.08];
const pink = [0.15, 5.2, 1.45];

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
  readonly [number, number[], number, number, number]
>;

export async function createRenderer(device: GPUDevice, shader: string) {
  const format = navigator.gpu.getPreferredCanvasFormat();
  const draw = await createDraw(device, shader, format);
  return (canvas: HTMLCanvasElement, name: keyof typeof symbols) => {
    const context = canvas.getContext('webgpu');
    if (!context) throw new Error('WebGPU canvas unavailable');
    context.configure({ device, format, alphaMode: 'premultiplied' });
    return (time: number) => draw(context.getCurrentTexture().createView(), name, time);
  };
}

export async function createDraw(device: GPUDevice, shader: string, format: GPUTextureFormat) {
  const module = device.createShaderModule({ code: shader });
  const pipeline = await device.createRenderPipelineAsync({
    layout: 'auto',
    vertex: { module },
    fragment: { module, targets: [{ format }] },
  });

  // One uniform shared by the sequential draws. Matches Config in shader.ts.
  const data = new Float32Array(20);
  const shape = new Uint32Array(data.buffer, 76);
  const uniform = device.createBuffer({
    size: data.byteLength,
    usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST,
  });
  const group = device.createBindGroup({
    layout: pipeline.getBindGroupLayout(0),
    entries: [{ binding: 0, resource: { buffer: uniform } }],
  });

  return (view: GPUTextureView, name: keyof typeof symbols, time: number) => {
    const [kind, tint, tilt, yaw, roll] = symbols[name];
    mat4.rotationX(tilt + 0.15 * Math.sin(time * 0.55), data);
    mat4.rotateY(data, yaw + 0.25 * Math.sin(time * 0.43), data);
    mat4.rotateZ(data, roll + 0.09 * Math.sin(time * 0.37), data);
    data.set(tint, 16);
    shape[0] = kind;
    device.queue.writeBuffer(uniform, 0, data);
    const encoder = device.createCommandEncoder();
    const pass = encoder.beginRenderPass({
      colorAttachments: [
        {
          view,
          clearValue: [0, 0, 0, 0],
          loadOp: 'clear',
          storeOp: 'store',
        },
      ],
    });
    pass.setPipeline(pipeline);
    pass.setBindGroup(0, group);
    pass.draw(3);
    pass.end();
    device.queue.submit([encoder.finish()]);
  };
}
