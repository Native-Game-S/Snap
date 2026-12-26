"""Render per-thunk HC evidence from the unmodified image; output Markdown to stdout."""
from callers import Image, original_image
from bridge_guard import relinker_metrics


# Key: low 12 bits of the original 0x05f40xxx import thunk, not source line numbers.
FLOW = {
    0x0d0: '未检查：设置跟踪后继续取 [rsi]，没有网络状态分支。',
    0x0e0: '未检查：五个日志调用返回后继续清理或执行原控制流。',
    0x0f0: '检查：js 055f66bb 直接进入尾声，绕过 055f6464 的客户端构造；055ea1e8 保存 eax。仅证明初始化失败传播。',
    0x100: '检查：055f92c0 jns 055f92f2；失败落入 055f92c2，055f92e0 记录错误。',
    0x1f0: '未检查：0561463b 先置输出为零，05614645 比较输出级别，非 HRESULT。',
    0x200: '检查：失败分别跳 05630bab、05631143，前者清理并返 ebx，后者释放引用。',
    0x210: '检查：失败跳 0562fb72，写 [rdi+7c]=3 并清理。',
    0x220: '未检查：05630ba1 存 rax 至 [rsi+80]，没有判空；创建失败时 05630977 已分流。',
    0x230: '未检查：析构、替换和失败清理都不消费 eax；05630bc8 返回原 ebx。',
    0x240: '仅尾调：转交调用者，当前位置无失败分支。',
    0x250: '仅尾调：透传查询结果，未证实上层错误处理。',
    0x260: '检查：两个设置 URL 路径分别 js 05630bab、05631143 清理。',
    0x270: '混合：05630b81 检查并跳清理，05631d9c/1dbb 保存 eax，三个尾调透传。',
    0x280: '混合：三个尾调透传；05632115 存 ebx 后析构临时字符串。',
    0x290: '混合：05630b37 检查并跳清理，05633302/3371 保存 eax，两个尾调透传。',
    0x2f0: '混合：05630409 检查输出指针而非 eax，0563053d 构造字符串，056304f7 尾调。',
    0x300: '混合：05630321 检查并跳 0563039a，056303b7 尾调。',
    0x310: '混合：05630395 覆盖 rax 返回容器，无失败检查；056303c7 尾调。',
    0x320: '未检查：0562fe50 预置状态码 0，0562fe5d 读输出并覆盖 eax。',
    0x330: '混合：0562fc5f 检查并跳 0562fded，05630737 尾调。',
    0x340: '仅尾调：未证明上层会检查平台错误信息查询失败。',
    0x350: '混合：0562feb2 只检查输出指针，05630747 尾调。',
    0x360: '混合：0562ffe2 继续初始化容器，未检查 eax；05630757 尾调。',
    0x370: '混合：05630049 继续读输出并初始化临时对象，未检查 eax；05630767 尾调。',
    0x3c0: '混合：056309d6 检查并跳 05630bab，05632748 只检查输出布尔值。',
}


def audit():
    image = Image(original_image())
    stats = relinker_metrics()
    targets = {addr: name for name, addr, *_ in stats['patches'] if name.startswith('hc_')}
    refs = image.direct(targets)
    for target, name in targets.items():
        evidence = []
        for site in refs[target]:
            start = image.owner(site)
            if start is not None:
                block = list(image.disasm(start, site + 5 - start))
                if not block or block[-1][0] != site:
                    raise ValueError(f'check instruction boundary at {site:#x}')
            owner = f'{start:08x}' if start else '叶函数'
            code = list(image.disasm(site, 75))
            insns = code[:1 if code[0][2] == 'jmp' else 5]
            line = '; '.join(f'{m} {o}'.strip() for _, _, m, o in insns)
            evidence.append(f'`{owner}/{site:08x}: {line}`')
        if not evidence:
            raise ValueError(f'no direct caller of {name}')
        flow = FLOW.get(target & 0xfff)
        if flow is None:
            if not any('js 0x5630bab' in entry for entry in evidence):
                raise ValueError(name)
            flow = '检查：复制请求时 js 05630bab，05630bbe 判断句柄，05630bc8 返回原错误。'
            if any('jmp ' in entry for entry in evidence):
                flow = '混合：独立设置入口尾调透传；' + flow
        action = {'unreachable': '0x800704CF', 'null_handle': 'NULL', 'void': 'InlineRet'}[stats['offline'][name]]
        yield name, f'`{action}`。{flow}' + '<br>' + '<br>'.join(evidence)


if __name__ == '__main__':
    for label, result in audit():
        print(f'| `{label}` | {result} |')
