import { readFileSync } from "node:fs";
import { monitorEventLoopDelay } from "node:perf_hooks";

function readCpuSample(path) {
  try {
    return readFileSync(path, "utf8");
  } catch (error) {
    if (error.code === "ENOENT" || error.code === "EACCES" || error.code === "EPERM") return "";
    throw error;
  }
}

export function traceMeshCpu() {
  const resolution = 10;
  const loop = monitorEventLoopDelay({ resolution });
  const started = performance.now();
  loop.enable();
  process.once("exit", () => {
    loop.disable();
    const ms = (ns) => (ns / 1e6).toFixed(3);
    console.log(`MESH CPU node scope=whole-run resolution_ms=${resolution} samples=${loop.count} p99_ms=${ms(loop.percentile(99))} max_ms=${ms(loop.max)}`);
  });

  return (phase, window = "A2") => {
    const elapsed = (performance.now() - started).toFixed(3);
    for (const scope of ["dind", "pod", "host"]) {
      const dir = `/run/mesh-cpu/${scope}`;
      if (scope !== "host") {
        const stat = readCpuSample(`${dir}/cpu.stat`);
        const counters = [...stat.matchAll(/^(usage_usec|nr_periods|nr_throttled|throttled_usec) (\d+)$/gm)]
          .map(([, key, value]) => `${key}=${value}`).join(" ");
        if (counters) console.log(`MESH CPU ${window} scope=${scope} phase=${phase} elapsed_ms=${elapsed} ${counters}`);
      }
      const pressure = readCpuSample(scope === "host" ? "/proc/pressure/cpu" : `${dir}/cpu.pressure`).trim();
      for (const sample of pressure ? pressure.split("\n") : []) {
        console.log(`MESH CPU PSI ${window} scope=${scope} phase=${phase} elapsed_ms=${elapsed} ${sample}`);
      }
    }
  };
}
