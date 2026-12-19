/**
 * The helpers, for the modules of an esbuild bundle written as an ES module.
 * The esbuild plugin binds them from this file, by its path, rather than
 * from `tsover-runtime`: esbuild writes a `require` of a module it leaves
 * out of such a bundle as a call that throws, and a CommonJS module in it
 * binds the helpers with a `require`. This module is in the bundle, and its
 * import of `tsover-runtime`, left out or not, is an import.
 */

export {
  __tsover_add,
  __tsover_div,
  __tsover_mod,
  __tsover_mul,
  __tsover_pow,
  __tsover_sub,
} from 'tsover-runtime';
