import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

const repositoryRoot = dirname(dirname(fileURLToPath(import.meta.url)));
const scriptsSource = readFileSync(
  join(repositoryRoot, 'cli', 'src', 'native', 'react', 'scripts.rs'),
  'utf8',
);

const PERFORMED_WORK = 1;

function embeddedScript(name) {
  const marker = `pub const ${name}: &str = r#"`;
  const start = scriptsSource.indexOf(marker);
  assert.notEqual(start, -1, `${name} should be defined in scripts.rs`);
  const bodyStart = start + marker.length;
  const end = scriptsSource.indexOf('\n"#;', bodyStart);
  assert.notEqual(end, -1, `${name} should terminate its raw string`);
  return scriptsSource.slice(bodyStart, end);
}

const RENDERS_INIT = embeddedScript('RENDERS_INIT');

function startProfiler() {
  const hook = {};
  const window = { __REACT_DEVTOOLS_GLOBAL_HOOK__: hook };
  const context = vm.createContext({
    window,
    performance: { now: () => 0 },
    requestAnimationFrame: () => 1,
    cancelAnimationFrame: () => {},
  });
  vm.runInContext(RENDERS_INIT, context);
  return {
    commit(current) {
      hook.onCommitFiberRoot(1, { current });
    },
    stats(name) {
      const data = window.__AB_RENDERS__;
      assert.ok(data, 'profiler should expose __AB_RENDERS__');
      return Object.prototype.hasOwnProperty.call(data, name) ? data[name] : null;
    },
  };
}

function component(name) {
  return { name };
}

function fiber({
  tag = 0,
  type,
  flags,
  effectTag,
  subtreeFlags,
  alternate = null,
  child = null,
  sibling = null,
  props = {},
} = {}) {
  const node = {
    tag,
    type,
    alternate,
    child,
    sibling,
    memoizedProps: props,
    memoizedState: null,
  };
  if (flags !== undefined) node.flags = flags;
  if (effectTag !== undefined) node.effectTag = effectTag;
  if (subtreeFlags !== undefined) node.subtreeFlags = subtreeFlags;
  return node;
}

function chain(nodes) {
  for (let index = 0; index < nodes.length - 1; index += 1) {
    nodes[index].sibling = nodes[index + 1];
  }
  return nodes[0];
}

test('bailouts_do_not_increment_renders', () => {
  const profiler = startProfiler();
  const app = component('App');
  const child = component('Child');

  const mountedChild = fiber({
    type: child,
    flags: PERFORMED_WORK,
    subtreeFlags: PERFORMED_WORK,
  });
  const mountedApp = fiber({
    type: app,
    flags: PERFORMED_WORK,
    subtreeFlags: PERFORMED_WORK,
    child: mountedChild,
  });
  profiler.commit(mountedApp);
  assert.equal(profiler.stats('App').count, 1);
  assert.equal(profiler.stats('Child').count, 1);

  const reusedChild = fiber({
    type: child,
    flags: 0,
    subtreeFlags: 0,
    alternate: mountedChild,
  });
  const rerenderedApp = fiber({
    type: app,
    flags: PERFORMED_WORK,
    subtreeFlags: 0,
    alternate: mountedApp,
    child: reusedChild,
  });
  profiler.commit(rerenderedApp);
  assert.equal(profiler.stats('App').count, 2);
  assert.equal(
    profiler.stats('Child').count,
    1,
    'a reused child must not count as a render',
  );

  const bailedApp = fiber({
    type: app,
    flags: 0,
    subtreeFlags: 0,
    alternate: rerenderedApp,
    child: reusedChild,
  });
  profiler.commit(bailedApp);
  assert.equal(
    profiler.stats('App').count,
    2,
    'a bailed-out component must not count as a render',
  );
  assert.equal(profiler.stats('Child').count, 1);
});

test('idle_sibling_does_not_hide_updated_sibling', () => {
  const profiler = startProfiler();
  const idle = component('Idle');
  const updated = component('Updated');
  const root = component('Root');

  const mountedIdle = fiber({
    type: idle,
    flags: PERFORMED_WORK,
    subtreeFlags: 0,
  });
  const mountedUpdated = fiber({
    type: updated,
    flags: PERFORMED_WORK,
    subtreeFlags: 0,
  });
  const mountedRoot = fiber({
    type: root,
    flags: PERFORMED_WORK,
    subtreeFlags: PERFORMED_WORK,
    child: chain([mountedIdle, mountedUpdated]),
  });
  profiler.commit(mountedRoot);
  assert.equal(profiler.stats('Idle').count, 1);
  assert.equal(profiler.stats('Updated').count, 1);

  const reusedIdle = fiber({
    type: idle,
    flags: 0,
    subtreeFlags: 0,
    alternate: mountedIdle,
  });
  const rerenderedUpdated = fiber({
    type: updated,
    flags: PERFORMED_WORK,
    subtreeFlags: 0,
    alternate: mountedUpdated,
  });
  const rerenderedRoot = fiber({
    type: root,
    flags: PERFORMED_WORK,
    subtreeFlags: PERFORMED_WORK,
    alternate: mountedRoot,
    child: chain([reusedIdle, rerenderedUpdated]),
  });
  profiler.commit(rerenderedRoot);

  assert.equal(profiler.stats('Idle').count, 1, 'an idle sibling must not count');
  assert.equal(
    profiler.stats('Updated').count,
    2,
    'an updated sibling after an idle one must still be counted',
  );
});

test('child_update_survives_parent_bailout', () => {
  const profiler = startProfiler();
  const parent = component('Parent');
  const child = component('Child');

  const mountedChild = fiber({
    type: child,
    flags: PERFORMED_WORK,
    subtreeFlags: PERFORMED_WORK,
    props: { value: 1 },
  });
  const mountedParent = fiber({
    type: parent,
    flags: PERFORMED_WORK,
    subtreeFlags: PERFORMED_WORK,
    child: mountedChild,
  });
  profiler.commit(mountedParent);

  const updatedChild = fiber({
    type: child,
    flags: PERFORMED_WORK,
    subtreeFlags: 0,
    alternate: mountedChild,
    props: { value: 2 },
  });
  const bailedParent = fiber({
    type: parent,
    flags: 0,
    subtreeFlags: PERFORMED_WORK,
    alternate: mountedParent,
    child: updatedChild,
  });
  profiler.commit(bailedParent);

  assert.equal(
    profiler.stats('Parent').count,
    1,
    'a bailed-out parent must not count as a render',
  );
  assert.equal(
    profiler.stats('Child').count,
    2,
    'a changed child below a bailout must still count',
  );
});

test('legacy_effect_tag_counts_real_work', () => {
  const profiler = startProfiler();
  const legacy = component('Legacy');
  const idle = component('Idle');

  const mountedLegacy = fiber({ type: legacy, effectTag: PERFORMED_WORK });
  profiler.commit(mountedLegacy);
  const rerenderedLegacy = fiber({
    type: legacy,
    effectTag: PERFORMED_WORK,
    alternate: mountedLegacy,
  });
  profiler.commit(rerenderedLegacy);
  assert.equal(profiler.stats('Legacy').count, 2);

  const mountedIdle = fiber({ type: idle, effectTag: PERFORMED_WORK });
  profiler.commit(mountedIdle);
  const reusedIdle = fiber({
    type: idle,
    effectTag: 0,
    alternate: mountedIdle,
  });
  profiler.commit(reusedIdle);
  assert.equal(
    profiler.stats('Idle').count,
    1,
    'an effectTag without PerformedWork must not count as a render',
  );
});

test('prototype_names_do_not_drop_siblings', () => {
  const profiler = startProfiler();
  const names = ['toString', 'constructor', '__proto__', 'hasOwnProperty'];
  const children = names.map((name) =>
    fiber({ type: component(name), flags: PERFORMED_WORK }),
  );
  const root = fiber({
    type: component('Root'),
    flags: PERFORMED_WORK,
    child: chain(children),
  });

  profiler.commit(root);

  assert.equal(profiler.stats('Root').count, 1);
  for (const name of names) {
    const stats = profiler.stats(name);
    assert.ok(stats, `${name} should be tracked`);
    assert.equal(stats.count, 1, `${name} should count its own render`);
  }
});
