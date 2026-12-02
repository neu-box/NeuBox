"""设备节点: "哪些是真的卡"（分配）和"容器要挂哪些节点"（--device）是两个集合。

前者是 ``scan_nodes`` / ``discover_nodes``：资源记账、major 判定、给谁哪几张
都以它为准，多一个 ``davinci_manager`` 就是多一张卡。
后者是 ``node_paths``：容器 ``--device`` 要带上驱动的管理设备，否则容器里的
第一次 NPU 初始化根本起不来。

用假 /dev（monkeypatch ``devices.os``）而不是真 ``/dev``: 真 /dev 依赖机器
装没装昇腾驱动，``mknod`` 又要 root。
"""

import os
from pathlib import Path
import re
import stat

import pytest

from neu_box.runtime import devices

# 实测节点布局（昇腾 910 机器）: 卡在 234，管理设备各占一个 major。
_CARDS = {'davinci0': (234, 0), 'davinci1': (234, 1), 'davinci2': (234, 2)}
_AUXILIARY = {
    'davinci_manager': (235, 0),
    'devmm_svm': (511, 0),
    'hisi_hdc': (510, 0),
}
# 昇腾节点必须**显式**配置的辅助节点。测试自带的局部清单（不引用生产常量，
# 否则就成了拿实现自证）：通过 NEU_BOX_AUXILIARY_DEVICES 注入模块。
ASCEND_AUXILIARY_NAMES = ('davinci_manager', 'devmm_svm', 'hisi_hdc')
ASCEND_AUXILIARY = ','.join(ASCEND_AUXILIARY_NAMES)


class _FakeStat:
    def __init__(self, mode, rdev=0):
        self.st_mode = mode
        self.st_rdev = rdev


class _FakeOS:
    """只够 ``devices.py`` 用的 ``os`` 替身（listdir / stat / major / minor）。"""

    path = os.path

    def __init__(self, entries):
        self.entries = dict(entries)

    def listdir(self, _root):
        return list(self.entries)

    def stat(self, path):
        name = path.rsplit('/', 1)[-1]
        if name not in self.entries:
            raise FileNotFoundError(path)
        return self.entries[name]

    major = staticmethod(os.major)
    minor = staticmethod(os.minor)


def _char(major, minor):
    return _FakeStat(stat.S_IFCHR | 0o660, os.makedev(major, minor))


def _fake_dev(monkeypatch, filter_pattern, extra=None, absent=(), auxiliary=None):
    entries = {name: _char(*spec) for name, spec in _CARDS.items()}
    entries.update({name: _char(*spec) for name, spec in _AUXILIARY.items()})
    entries.update(dict(extra or {}))
    for name in absent:
        entries.pop(name, None)
    monkeypatch.setattr(devices, 'os', _FakeOS(entries))
    monkeypatch.setattr(
        devices, 'env_text', lambda key: filter_pattern if key ==
        'NEU_BOX_DEVICE_FILTER' else '',
    )
    # 辅助清单没有内置的厂商默认值（默认是空）：测试要固定环境，否则会读到
    # 跑测试这台机器上的真实 worker.env 或包内 profile 模板。
    monkeypatch.setattr(
        devices, 'PACKAGED_WORKER_DEFAULT',
        Path('/nonexistent/worker.env.example'),
    )
    monkeypatch.setenv('NEU_BOX_AUXILIARY_DEVICES', auxiliary or '')


# ── 分配口径: 只有卡 ─────────────────────────────────────────────


def test_scan_nodes_counts_only_the_cards(monkeypatch):
    """``scan_nodes`` 是"这台机器上有几张卡" —— 管理设备不在里面。

    变异: 把 ``davinci_manager`` 塞进 ``NEU_BOX_DEVICE_FILTER`` 的匹配集
    （或者让 ``scan_nodes`` 也认辅助节点），这条会红。
    """
    _fake_dev(monkeypatch, 'davinci[0-9]+')

    assert [path for path, _device in devices.scan_nodes()] == [
        '/dev/davinci0', '/dev/davinci1', '/dev/davinci2',
    ]


def test_discover_nodes_ignores_auxiliary_nodes(monkeypatch):
    """记账口径: 辅助节点一个都不能进。

    ``discover_nodes`` 喂的是 ``scheduling/resources.py`` 的可用卡数、
    ``SbxManager._device_major`` 的受管 major 判定和 ``/sandbox/*`` 的
    ``all_devices``。多一个 235:0 就多一张卡，而且 major 从 234 变成两个 →
    ``_device_major`` 直接抛"受管设备包含多个 major"。
    """
    _fake_dev(monkeypatch, 'davinci[0-9]+')

    managed = devices.discover_nodes()

    assert managed == ['234:0', '234:1', '234:2']
    assert {device.split(':', 1)[0] for device in managed} == {'234'}


def test_card_major_is_the_only_major_in_the_allocation_set(monkeypatch):
    """分配集合里只有一个 major —— 这是 native sandbox 能工作的前提。"""
    _fake_dev(monkeypatch, 'davinci[0-9]+')

    majors = {int(device.split(':', 1)[0]) for device in devices.discover_nodes()}

    assert majors == {234}


# ── 挂载口径: 卡 + 驱动管理设备 ─────────────────────────────────

def test_node_paths_adds_the_explicitly_configured_auxiliary_nodes(monkeypatch):
    """显式配了昇腾清单时，容器 ``--device`` 必须带上 manager / hdc / svm。

    变异: ``node_paths`` 退回成 ``scan_nodes`` 的纯路径投影（就是改之前的
    样子），这条会红 —— 也就是漏掉了 manager / hdc / devmm_svm。
    """
    _fake_dev(monkeypatch, 'davinci[0-9]+', auxiliary=ASCEND_AUXILIARY)

    paths = devices.node_paths()

    assert paths[:3] == ['/dev/davinci0', '/dev/davinci1', '/dev/davinci2']
    for name in ASCEND_AUXILIARY_NAMES:
        assert f'/dev/{name}' in paths, f'{name} 必须挂进容器'


def test_auxiliary_nodes_cannot_come_from_the_card_filter(monkeypatch):
    """辅助节点永远不在 ``davinci[0-9]+`` 的匹配集里。

    这就是它们必须单独列的原因，也是"把它们并进 filter 就好了"这种改法
    在这里会红的原因。
    """
    _fake_dev(monkeypatch, 'davinci[0-9]+', auxiliary=ASCEND_AUXILIARY)
    regex = re.compile('davinci[0-9]+')

    for name in ASCEND_AUXILIARY_NAMES:
        assert not regex.fullmatch(name)
        assert f'/dev/{name}' not in [
            path for path, _device in devices.scan_nodes()
        ]


def test_no_managed_card_means_no_device_nodes_at_all(monkeypatch):
    """一张受管卡都没有时不挂任何节点。

    没有受管 major 就没有 BPF 强制，此时把辅助节点递出去是白给设备访问权。
    """
    _fake_dev(monkeypatch, 'nvidia[0-9]+')

    assert devices.node_paths() == []


def test_node_paths_skips_missing_and_non_character_auxiliary_nodes(monkeypatch):
    """辅助节点不存在、或者同名但不是字符设备 → 跳过，不塞进 ``--device``。"""
    _fake_dev(monkeypatch, 'davinci[0-9]+', auxiliary=ASCEND_AUXILIARY, extra={
        'devmm_svm': _FakeStat(stat.S_IFREG | 0o644, 0),  # 同名普通文件
    }, absent=('hisi_hdc',))

    paths = devices.node_paths()

    assert '/dev/davinci_manager' in paths
    assert '/dev/devmm_svm' not in paths
    assert '/dev/hisi_hdc' not in paths


def test_auxiliary_node_paths_reports_what_exists(monkeypatch):
    _fake_dev(monkeypatch, 'davinci[0-9]+', auxiliary=ASCEND_AUXILIARY)

    assert devices.auxiliary_node_paths() == [
        '/dev/davinci_manager', '/dev/devmm_svm', '/dev/hisi_hdc',
    ]


# ── 和调用点对上 ─────────────────────────────────────────────────

def test_container_host_config_receives_the_auxiliary_nodes(monkeypatch, tmp_path):
    """真正 ``--device`` 的地方拿到的是 ``node_paths()`` 的完整结果。

    变异: ``execution/docker.py`` 里改成 ``scan_nodes()``（或自己拼路径），
    这条会红 —— 上面几条只证明了 ``node_paths`` 对，这条证明它被用上了。
    """
    from neu_box.execution.docker import DockerCommandExecutor

    _fake_dev(monkeypatch, 'davinci[0-9]+', auxiliary=ASCEND_AUXILIARY)
    monkeypatch.setattr(
        'neu_box.execution.docker.SbxManager.get_instance',
        classmethod(lambda cls: object()),
    )
    captured = {}

    class _API:
        def create_host_config(self, **options):
            captured.update(options)
            return {}

        def create_container(self, _image, **_options):
            return {'Id': 'container-id'}

        def start(self, _container_id):
            pass

    class _Client:
        api = _API()

    executor = DockerCommandExecutor(
        task={'target_spec': {'image': 'image:tag'}, 'command': 'echo ok'},
        sandbox_name='sbx_yuxd_task-1.slice', devices=[],
        log_path=str(tmp_path / 'task.log'),
    )

    executor._start_container(_Client())

    assert captured['devices'] == devices.node_paths()
    assert '/dev/davinci_manager' in captured['devices']


# ── 辅助节点清单可配（NEU_BOX_AUXILIARY_DEVICES） ────────────────


def _fake_dev_with_env(monkeypatch, filter_pattern, auxiliary=None, extra=None, absent=()):
    """``_fake_dev`` 的扩展版：还能设 ``NEU_BOX_AUXILIARY_DEVICES``。"""
    entries = {name: _char(*spec) for name, spec in _CARDS.items()}
    entries.update({name: _char(*spec) for name, spec in _AUXILIARY.items()})
    entries.update(dict(extra or {}))
    for name in absent:
        entries.pop(name, None)
    monkeypatch.setattr(devices, 'os', _FakeOS(entries))
    values = {'NEU_BOX_DEVICE_FILTER': filter_pattern}
    if auxiliary is not None:
        values['NEU_BOX_AUXILIARY_DEVICES'] = auxiliary
    monkeypatch.setattr(
        devices, 'env_text',
        lambda key: filter_pattern if key == 'NEU_BOX_DEVICE_FILTER' else '',
    )
    monkeypatch.setattr(
        devices, 'PACKAGED_WORKER_DEFAULT',
        Path('/nonexistent/worker.env.example'),
    )
    for key, value in values.items():
        monkeypatch.setenv(key, value)


def test_default_auxiliary_list_is_empty(monkeypatch):
    """不配这个键时没有辅助节点 —— 与 NVIDIA 默认一致。

    旧版本这里默认是昇腾那三个；现在昇腾节点必须显式写清单。
    """
    monkeypatch.setattr(
        devices, 'PACKAGED_WORKER_DEFAULT',
        Path('/nonexistent/worker.env.example'),
    )
    monkeypatch.delenv('NEU_BOX_AUXILIARY_DEVICES', raising=False)

    assert devices.auxiliary_device_names() == ()
    assert devices.AUXILIARY_DEVICE_NAMES == ()


def test_packaged_ascend_profile_supplies_the_auxiliary_list(monkeypatch, tmp_path):
    """env 里缺这个键时，取**包里选中的** Worker profile 模板（Ascend 三节点）。"""
    packaged = tmp_path / 'worker.env.example'
    packaged.write_text(
        f'NEU_BOX_AUXILIARY_DEVICES={ASCEND_AUXILIARY}\n', encoding='utf-8',
    )
    monkeypatch.setattr(devices, 'PACKAGED_WORKER_DEFAULT', packaged)
    monkeypatch.delenv('NEU_BOX_AUXILIARY_DEVICES', raising=False)

    assert devices.auxiliary_device_names() == ASCEND_AUXILIARY_NAMES


def test_packaged_nvidia_profile_means_no_auxiliary_nodes(monkeypatch, tmp_path):
    """NVIDIA profile 的模板是空清单：缺键 = 没有辅助节点（不是无卡）。"""
    packaged = tmp_path / 'worker.env.example'
    packaged.write_text(
        'NEU_BOX_DEVICE_FILTER=nvidia[0-9]+\nNEU_BOX_AUXILIARY_DEVICES=\n',
        encoding='utf-8',
    )
    monkeypatch.setattr(devices, 'PACKAGED_WORKER_DEFAULT', packaged)
    monkeypatch.delenv('NEU_BOX_AUXILIARY_DEVICES', raising=False)

    assert devices.auxiliary_device_names() == ()


def test_explicit_empty_value_overrides_the_packaged_profile(monkeypatch, tmp_path):
    """显式空值压过模板：站点可以只关辅助节点而不换 profile。"""
    packaged = tmp_path / 'worker.env.example'
    packaged.write_text(
        f'NEU_BOX_AUXILIARY_DEVICES={ASCEND_AUXILIARY}\n', encoding='utf-8',
    )
    monkeypatch.setattr(devices, 'PACKAGED_WORKER_DEFAULT', packaged)
    monkeypatch.setenv('NEU_BOX_AUXILIARY_DEVICES', '')

    assert devices.auxiliary_device_names() == ()


def test_packaged_profile_fallback_does_not_write_os_environ(monkeypatch, tmp_path):
    """只读模板补缺，不写 os.environ：否则会挡住旧 worker.env 的小写别名迁移。"""
    packaged = tmp_path / 'worker.env.example'
    packaged.write_text(
        f'NEU_BOX_AUXILIARY_DEVICES={ASCEND_AUXILIARY}\n', encoding='utf-8',
    )
    monkeypatch.setattr(devices, 'PACKAGED_WORKER_DEFAULT', packaged)
    monkeypatch.delenv('NEU_BOX_AUXILIARY_DEVICES', raising=False)

    assert devices.auxiliary_device_names() == ASCEND_AUXILIARY_NAMES
    assert 'NEU_BOX_AUXILIARY_DEVICES' not in os.environ


def test_ascend_auxiliary_list_must_be_configured_explicitly(monkeypatch):
    """昇腾节点的三个管理设备是**显式示例**，不再是泛用默认值。"""
    assert ASCEND_AUXILIARY_NAMES == (
        'davinci_manager', 'devmm_svm', 'hisi_hdc',
    )
    monkeypatch.setenv(
        'NEU_BOX_AUXILIARY_DEVICES',
        ','.join(ASCEND_AUXILIARY_NAMES),
    )
    _fake_dev_with_env(monkeypatch, 'davinci[0-9]+')

    assert devices.auxiliary_device_names() == ASCEND_AUXILIARY_NAMES
    paths = devices.node_paths()
    for name in ASCEND_AUXILIARY_NAMES:
        assert f'/dev/{name}' in paths
    # 显式配了辅助节点也仍然不改变分配口径。
    assert devices.discover_nodes() == ['234:0', '234:1', '234:2']


def test_auxiliary_list_can_be_replaced(monkeypatch):
    """换成别的厂商的节点：挂载口径跟着变。"""
    monkeypatch.setenv('NEU_BOX_AUXILIARY_DEVICES', 'nvidiactl,nvidia-uvm')
    _fake_dev_with_env(
        monkeypatch, 'nvidia[0-9]+',
        extra={
            'nvidia0': _char(195, 0),
            'nvidiactl': _char(195, 255),
            'nvidia-uvm': _char(511, 0),
        },
    )

    assert devices.auxiliary_device_names() == ('nvidiactl', 'nvidia-uvm')
    paths = devices.node_paths()
    assert '/dev/nvidiactl' in paths
    assert '/dev/nvidia-uvm' in paths
    # 昇腾那三个即使存在也不该再被挂进去。
    assert '/dev/davinci_manager' not in paths


def test_empty_auxiliary_list_means_none(monkeypatch):
    """显式空串 = 这台机器没有辅助节点（与不配这个键同义）。"""
    monkeypatch.setenv('NEU_BOX_AUXILIARY_DEVICES', '')
    _fake_dev_with_env(monkeypatch, 'davinci[0-9]+')

    assert devices.auxiliary_device_names() == ()
    assert devices.auxiliary_node_paths() == []
    # 没有辅助节点不等于没有卡：分配口径照旧。
    assert devices.discover_nodes() == ['234:0', '234:1', '234:2']
    assert devices.node_paths() == [
        '/dev/davinci0', '/dev/davinci1', '/dev/davinci2',
    ]


def test_auxiliary_list_supports_commas_and_spaces(monkeypatch):
    for raw in ('a,b,c', 'a, b  c', ' a ,b ,,c '):
        monkeypatch.setenv('NEU_BOX_AUXILIARY_DEVICES', raw)
        assert devices.auxiliary_device_names() == ('a', 'b', 'c'), raw


def test_auxiliary_nodes_never_count_as_cards(monkeypatch):
    """不管清单怎么配，分配口径只认 filter 匹配到的卡。

    变异：让 ``scan_nodes`` 也看辅助清单 —— 这张表会多出节点，资源账跟着错。
    """
    monkeypatch.setenv('NEU_BOX_AUXILIARY_DEVICES', 'davinci0,davinci_manager')
    _fake_dev_with_env(monkeypatch, 'davinci[0-9]+')

    # 分配口径：仍然只有三张卡，且 major 还是单一那个。
    assert devices.discover_nodes() == ['234:0', '234:1', '234:2']
    # 挂载口径：清单里出现过的节点都在（受管卡本来就在）。
    paths = devices.node_paths()
    assert paths.count('/dev/davinci0') == 1
