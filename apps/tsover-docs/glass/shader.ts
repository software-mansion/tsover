/// <reference types="@webgpu/types" />
// Glass studio adapted from the wts2026 slides.
import { history, type Taa } from '@typegpu/kit';
import { tgpu, d, std } from 'typegpu';
import { sdBox2d, sdDisk, opExtrudeZ } from '@typegpu/sdf';
import { perlin3d } from '@typegpu/noise';

const glassIOR = 1.46;
export const Config = d.struct({
  model: d.mat4x4f,
  absorption: d.vec3f,
  shape: d.u32,
});
export const config = tgpu.accessor(Config);

// Every silhouette has exactly .28 world units of depth, including its bevel.
const field = (p: d.v3f) => {
  'use gpu';
  let face = d.f32(0);
  const kind = config.$.shape;
  if (kind === 0) {
    face = std.min(sdBox2d(p.xy, d.vec2f(0.685, 0.195)), sdBox2d(p.xy, d.vec2f(0.195, 0.685)));
  } else if (kind === 1) {
    face = std.max(sdDisk(p.xy, 0.69), -sdDisk(p.xy, 0.29));
  } else if (kind === 2) {
    face = sdBox2d(p.xy, d.vec2f(0.615));
  } else {
    face = sdBox2d(p.xy, d.vec2f(0.83, 0.195));
  }
  return opExtrudeZ(p, face + 0.02, 0.085) - 0.055;
};
const normalAt = (p: d.v3f) => {
  'use gpu';
  const e = 0.001;
  return std.normalize(
    d.vec3f(
      field(p + d.vec3f(e, 0, 0)) - field(p - d.vec3f(e, 0, 0)),
      field(p + d.vec3f(0, e, 0)) - field(p - d.vec3f(0, e, 0)),
      field(p + d.vec3f(0, 0, e)) - field(p - d.vec3f(0, 0, e)),
    ),
  );
};

// Analytic HDR environment map: a cool cyclorama, dark flags, broad softboxes
// and a warm ribbon. It stays fixed in world space as the glass rotates.
const environment = (direction: d.v3f) => {
  'use gpu';
  const v = std.normalize(direction);
  const sky = std.smoothstep(-0.55, 0.8, v.y);
  let color = std.mix(d.vec3f(0.72, 0.78, 0.88), d.vec3f(0.98, 1, 1.04), sky);
  const longitude = std.atan2(v.x, v.z);
  const flag =
    (1 - std.smoothstep(0.16, 0.26, std.abs(longitude + 0.8))) *
    (1 - std.smoothstep(0.65, 0.9, std.abs(v.y)));
  color = std.mix(color, d.vec3f(0.055, 0.075, 0.14), flag * 0.75);
  const window =
    (1 - std.smoothstep(0.34, 0.43, std.abs(longitude - 0.75))) *
    (1 - std.smoothstep(0.24, 0.32, std.abs(v.y - 0.4)));
  color += d.vec3f(2.5, 2.45, 2.35) * window;
  const strip =
    (1 - std.smoothstep(0.035, 0.1, std.abs(v.y - 0.65 + v.x * 0.18))) *
    std.smoothstep(-0.5, 0.25, v.z);
  color += d.vec3f(1.8, 1.95, 2.2) * strip;
  const warm = std.pow(std.max(0, std.dot(v, std.normalize(d.vec3f(-0.9, 0.1, -0.8)))), 12);
  color += d.vec3f(0.5, 0.17, 0.12) * warm;
  const backWindow =
    (1 - std.smoothstep(0.2, 0.38, std.abs(std.abs(longitude) - 2.6))) *
    (1 - std.smoothstep(0.4, 0.7, std.abs(v.y + 0.1)));
  color += d.vec3f(1.25, 1.3, 1.4) * backWindow;
  const backFlag =
    (1 - std.smoothstep(0.06, 0.15, std.abs(longitude + 2.95))) *
    (1 - std.smoothstep(0.4, 0.75, std.abs(v.y)));
  color = std.mix(color, d.vec3f(0.22, 0.29, 0.43), backFlag * 0.65);
  const rearStrip =
    (1 - std.smoothstep(0.035, 0.11, std.abs(v.x + v.y * 0.55 - 0.08))) *
    (1 - std.smoothstep(-0.8, -0.2, v.z));
  color += d.vec3f(1.4, 1.45, 1.5) * rearStrip;
  return color;
};
const frostedEnvironment = (direction: d.v3f, roughness: number) => {
  'use gpu';
  const v = std.normalize(direction);
  const tangent = std.normalize(std.cross(v, d.vec3f(0.01, 1, 0.01)));
  const bitangent = std.cross(v, tangent);
  return (
    (environment(v) * 2 +
      environment(v + tangent * roughness) +
      environment(v - tangent * roughness) +
      environment(v + bitangent * roughness) +
      environment(v - bitangent * roughness)) /
    6
  );
};

const toWorld = (v: d.v3f) => {
  'use gpu';
  return (config.$.model * d.vec4f(v, 0)).xyz;
};
// Finite studio enclosure adds parallax across a flat slab's surface.
const studioAt = (point: d.v3f, direction: d.v3f, roughness: number) => {
  'use gpu';
  const worldPoint = toWorld(point);
  const worldRay = toWorld(direction);
  const b = std.dot(worldPoint, worldRay);
  const t = -b + std.sqrt(b * b + 9 - std.dot(worldPoint, worldPoint));
  return frostedEnvironment(std.normalize(worldPoint + worldRay * t), roughness);
};
const glassFresnel = (cosine: number) => {
  'use gpu';
  return 0.035 + 0.965 * std.pow(1 - std.saturate(cosine), 5);
};

const previousWorld = history.previously(toWorld);

export const glassFragment = (aa: Taa) =>
  tgpu.fragmentFn({
    in: { uv: d.vec2f },
    out: { color: d.vec4f, coverage: d.vec4f, motion: d.vec4f, depth: d.builtin.fragDepth },
  })((input) => {
    'use gpu';
    const uv = aa.unjitter(input.uv);
    const screen = d.vec2f(uv.x * 2 - 1, 1 - uv.y * 2);
    // The model is a pure rotation, so its inverse is its transpose.
    const inverse = std.transpose(config.$.model);
    const origin = (inverse * d.vec4f(screen, 3, 1)).xyz;
    const ray = (inverse * d.vec4f(0, 0, -1, 0)).xyz;
    let distance = d.f32(0);
    let hit = false;
    for (let i = 0; i < 72; i++) {
      const step = field(origin + ray * distance);
      if (step < 0.001) {
        hit = true;
        break;
      }
      distance += step;
      if (distance > 5) {
        break;
      }
    }
    if (!hit) return { color: d.vec4f(), coverage: d.vec4f(), motion: d.vec4f(), depth: 1 };
    const surface = origin + ray * distance;
    const geometricNormal = normalAt(surface);
    const grain = d.vec3f(
      perlin3d.sample(surface * 95),
      perlin3d.sample(surface * 95 + 17.3),
      perlin3d.sample(surface * 95 + 39.1),
    );
    const normal = std.normalize(geometricNormal + grain * 0.009);
    const reflected = studioAt(surface, std.reflect(ray, normal), 0.12);
    const entryFresnel = glassFresnel(std.dot(ray * -1, normal));
    let insideRay = std.refract(ray, normal, 1 / glassIOR);
    let position = surface - geometricNormal * 0.004;
    let pathLength = d.f32(0);
    let transmitted = d.vec3f(0);
    let throughput = d.f32(1);
    // Follow entry/exit refraction and up to three internal reflections.
    for (let bounce = 0; bounce < 3; bounce++) {
      let travel = d.f32(0);
      let exited = false;
      for (let j = 0; j < 56; j++) {
        const step = -field(position + insideRay * travel);
        if (step < 0.0008) {
          exited = true;
          break;
        }
        travel += std.max(step, 0.0005);
        if (travel > 3) {
          break;
        }
      }
      if (!exited) {
        break;
      }
      pathLength += travel;
      position += insideRay * travel;
      const exitNormal = normalAt(position);
      const outgoing = std.refract(insideRay, exitNormal * -1, glassIOR);
      const attenuation = std.exp(config.$.absorption * -pathLength);
      if (std.dot(outgoing, outgoing) > 0.001) {
        const exitFresnel = glassFresnel(std.dot(insideRay, exitNormal));
        transmitted +=
          studioAt(position, outgoing, 0.22) * attenuation * throughput * (1 - exitFresnel);
        throughput *= exitFresnel;
      }
      insideRay = std.reflect(insideRay, exitNormal);
      position -= exitNormal * 0.004;
    }
    transmitted +=
      studioAt(position, insideRay, 0.26) * std.exp(config.$.absorption * -pathLength) * throughput;
    const radiance = reflected * entryFresnel + transmitted * (1 - entryFresnel);
    // The triangle is stationary. Reproject the actual hit through the previous
    // model transform, in top-left UV coordinates, without the sample jitter.
    const world = toWorld(surface);
    const motion = (previousWorld(surface).xy - world.xy) * d.vec2f(0.5, -0.5);
    return {
      color: d.vec4f(1 - std.exp(radiance * -1.65), 1),
      coverage: d.vec4f(1),
      motion: d.vec4f(motion, 0, 0),
      depth: 0.5 - world.z * 0.5,
    };
  });

export const resolved = tgpu.bindGroupLayout({
  color: { texture: d.texture2d(d.f32) },
  coverage: { texture: d.texture2d(d.f32) },
});

export const composite = (premultiply: boolean) =>
  tgpu.fragmentFn({
    in: { position: d.builtin.position },
    out: d.vec4f,
  })(({ position }) => {
    'use gpu';
    const pixel = d.vec2i(position.xy);
    const alpha = std.saturate(std.textureLoad(resolved.$.coverage, pixel, 0).r);
    const linear = std.textureLoad(resolved.$.color, pixel, 0).rgb;
    const rgb = std.pow(std.saturate(linear / std.max(alpha, 0.001)), d.vec3f(1 / 2.2));
    return d.vec4f(premultiply ? rgb * alpha : rgb, alpha);
  });
