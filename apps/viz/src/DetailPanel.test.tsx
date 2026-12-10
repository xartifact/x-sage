import { expect, test } from 'bun:test';
import { renderToStaticMarkup } from 'react-dom/server';
import DetailPanel from './DetailPanel';
import ConceptBody from './ConceptBody';
import { graphLabel } from './graph-camera';
import { conceptName } from './types';
import type { GraphNode } from './types';

test('topology labels and details render immediately while only the selected body loads', () => {
  const node: GraphNode = {
    id: 'concept-with-a-distinctive-slug', atom: 'short summary', layer: 1, domain: [],
    confidence: 'confirmed', source: 'domain', triggers: [], filePath: '',
  };
  const other = { ...node, id: 'another', title: 'Related concept' };
  expect(graphLabel(node)).toBe(node.id);
  expect(conceptName(other)).toBe(other.title);
  expect(conceptName({ ...other, molecule: '# Legacy heading' })).toBe(other.title);
  const html = renderToStaticMarkup(
    <DetailPanel node={node} allNodes={[node, other]} onClose={() => {}} onEdit={() => {}}
      edges={[{ from: node.id, target: other.id, type: 'enables', confidence: 'confirmed' }]}>
      <ConceptBody kb="demo" slug={node.id} token="" />
    </DetailPanel>,
  );
  for (const value of [node.id, node.atom, other.title, '修订概念', '正在加载正文']) expect(html).toContain(value);
});

test('concept prose renders markdown while keeping embedded HTML inert', () => {
  const node: GraphNode = {
    id: 'untrusted-prose', atom: 'summary', layer: 2, domain: ['engineering'],
    confidence: 'hypothetical', source: 'personal', triggers: ['html'], filePath: '',
    molecule: '# Example\n\n**Bold**\n<script>alert(1)</script>\n<img src=x onerror=alert(1)>',
  };
  const html = renderToStaticMarkup(<DetailPanel node={node} edges={[]} allNodes={[node]} onClose={()=>{}}/>);
  expect(html).toContain('<strong>Bold</strong>');
  expect(html).not.toContain('<script>');
  expect(html).not.toContain('<img src=x');
  expect(html).toContain('&lt;script&gt;');
});

test('symmetric connections appear once and expose contextual actions', () => {
  const node: GraphNode = {
    id: 'first', atom: 'summary', layer: 2, domain: ['engineering'],
    confidence: 'hypothetical', source: 'personal', triggers: ['test'], filePath: '',
    molecule: '# First concept',
  };
  const other: GraphNode = {...node,id:'second',molecule:'# Second concept'};
  const html = renderToStaticMarkup(<DetailPanel node={node} allNodes={[node,other]} edges={[
    {from:'first',target:'second',type:'analogous-to',confidence:'hypothetical'},
    {from:'second',target:'first',type:'analogous-to',confidence:'hypothetical'},
  ]} onClose={()=>{}} onSelect={()=>{}} onEdit={()=>{}}/>);
  expect(html.match(/Second concept/g)?.length).toBe(1);
  expect(html).toContain('修订概念');
  expect(html).toContain('关联概念 · 1');
});
