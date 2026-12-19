// Any element, so that the JSX in the tests is about its operators only.
declare namespace JSX {
  interface IntrinsicElements {
    [name: string]: unknown;
  }
}
