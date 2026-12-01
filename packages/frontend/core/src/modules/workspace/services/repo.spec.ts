import { ObjectPool } from '@toeverything/infra';
import { describe, expect, test, vi } from 'vitest';

import { WorkspaceRepositoryService } from './repo';

function makeRepo() {
  const repo = Object.create(
    WorkspaceRepositoryService.prototype
  ) as WorkspaceRepositoryService;
  repo.pool = new ObjectPool<string, any>({
    onDelete: workspace => workspace.scope.dispose(),
  });
  return repo;
}

describe('WorkspaceRepositoryService.closeFlavour', () => {
  test('keeps a workspace alive while a reference is still held', () => {
    const repo = makeRepo();
    const dispose = vi.fn();
    const ref = repo.pool.put('cloud:live', {
      flavour: 'affine-cloud',
      scope: { dispose },
    } as any);

    repo.closeFlavour('affine-cloud');

    expect(dispose).not.toHaveBeenCalled();
    expect(repo.pool.objects.has('cloud:live')).toBe(true);

    ref.release();
  });

  test('disposes an unreferenced workspace', () => {
    const repo = makeRepo();
    const dispose = vi.fn();
    const ref = repo.pool.put('cloud:idle', {
      flavour: 'affine-cloud',
      scope: { dispose },
    } as any);
    ref.release();

    repo.closeFlavour('affine-cloud');

    expect(dispose).toHaveBeenCalledTimes(1);
    expect(repo.pool.objects.has('cloud:idle')).toBe(false);
  });
});
