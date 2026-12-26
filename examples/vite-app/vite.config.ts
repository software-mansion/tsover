import { defineConfig } from "vite";
import tsover from "unplugin-tsover/vite";

export default defineConfig({
  plugins: [tsover()],
});
