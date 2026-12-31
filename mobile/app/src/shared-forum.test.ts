import { expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { MessageComposer } from '@s3rch/forum-ui';
it('uses the shared package at the recorded s3r.ch release',()=>{
  const root = new URL('../vendor/s3rch-forum-ui/', import.meta.url);
  const source = JSON.parse(readFileSync(new URL('UPSTREAM.json',root),'utf8'));
  expect(source.repository).toBe('FyberLabs/s3r.ch');
  expect(source.release_tag).toMatch(/^v\d+\.\d+\.\d+$/);
  expect(source.source_version).toMatch(/^\d+\.\d+\.\d+$/);
  expect(readFileSync(new URL('src/MessageComposer.tsx',root),'utf8')).toContain('textarea');
  const html = renderToStaticMarkup(createElement(MessageComposer, {
    value:'Kept draft', onChange:()=>{}, onSend:()=>{throw Error('render cannot submit');},
    disabled:true,rows:4,maxLength:65536,sendLabel:'Send message',
  }));
  expect(html).toContain('<textarea'); expect(html).toContain('Kept draft');
  expect(html).toContain('disabled=""'); expect(html).not.toContain('action=');
});