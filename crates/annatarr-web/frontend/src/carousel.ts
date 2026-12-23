import { mount } from 'svelte';
import Controls from './Controls.svelte';

export function enhance(target: Element) {
  const controls = target.querySelector('.controls');
  const row = target.querySelector<HTMLElement>('.people');
  if (controls && row) mount(Controls, { target: controls, props: { row } });
}
