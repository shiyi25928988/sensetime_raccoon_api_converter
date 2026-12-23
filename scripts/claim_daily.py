#!/usr/bin/env python3
"""领小浣熊每日积分：注入 token cookie → 点「领取积分」→ 拖阿里云滑块（Playwright + 有头 Chrome）。

改造自 sensetime_de/scripts/claim_daily.py，随 xhx2api-rs 使用：
  - 账号清单从 stdin 读（JSON 数组，每项 {"id","phone","access_token","refresh_token"}），
    由 Rust 侧写入；不读本地账号文件，token 不进命令行、不落临时文件。
  - 先对所有账号 GET setting_info 查 daily_point_claim.status：claimed 直接记 already；
    全部已领则不启动浏览器。
  - Chrome 路径：--chrome-path > 环境变量 XHX_CHROME_PATH > 按平台自动探测 > Playwright 自带浏览器。
    UA 按平台取真实桌面 Chrome；--no-sandbox 仅 Linux 加。
  - 网络抖动（超时 / 连接重置 / 5xx）统一退避重试，单个账号异常不拖垮整批。
  - 每账号输出一行 `XHX_RESULT {"id","status","granted","detail"}`（stdout），最后一行
    `XHX_SUMMARY {...}`；进度与报错走 stderr。不打印 token，手机号脱敏。

流程（网页端 token 存 cookie：raccoon_token / raccoon_refresh_token，不用过登录表单）：
  GET  /work/home
  点「领取积分」→ POST /api/web/points/v2/daily-claim/prepare 拿 claim_token
  拖滑块 #aliyunCaptcha-sliding-slider（轨道 #aliyunCaptcha-sliding-wrapper）到最右
  → POST /api/web/points/v2/daily-claim {claim_token, captcha_param}
    成功回包: {"status":"claimed","granted_points":300,"available_points":...}

用法：
  python scripts/claim_daily.py --stdin [--chrome-path PATH] [--user-agent UA]
退出码：0 全部成功（claimed / already）；1 有失败；2 环境问题（缺 Playwright / Chrome）。
"""
from __future__ import annotations

import argparse
import json
import os
import platform
import re
import shutil
import sys
import time
import urllib.error
import urllib.request

ORIGIN = "https://xiaohuanxiong.com"
API_SETTING = ORIGIN + "/api/web/office/v3/setting_info"
SLIDER_HANDLE = "#aliyunCaptcha-sliding-slider"
SLIDER_TRACK = "#aliyunCaptcha-sliding-wrapper"
MAX_ATTEMPTS = 8

_UA = {
    "win32": ("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) "
              "Chrome/158.0.0.0 Safari/537.36"),
    "darwin": ("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) "
               "Chrome/158.0.0.0 Safari/537.36"),
}
_UA_DEFAULT = ("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) "
               "Chrome/158.0.0.0 Safari/537.36")


def log(msg: str) -> None:
    """进度信息一律走 stderr，stdout 只放 XHX_RESULT / XHX_SUMMARY。"""
    print(msg, file=sys.stderr, flush=True)


def mask_phone(phone: str) -> str:
    phone = phone or ""
    return (phone[:3] + "****" + phone[-4:]) if len(phone) >= 8 else "****"


def platform_ua() -> str:
    return _UA.get(sys.platform, _UA_DEFAULT)


def find_chrome(explicit: str) -> str | None:
    """返回 Chrome 可执行文件路径；都没有返回 None（交给 Playwright 自带浏览器）。"""
    cands: list[str] = []
    for c in (explicit, os.environ.get("XHX_CHROME_PATH", "")):
        if c and os.path.isfile(c):
            return c
    if sys.platform == "win32":
        for base in (os.environ.get("PROGRAMFILES", ""), os.environ.get("PROGRAMFILES(X86)", ""),
                     os.environ.get("LOCALAPPDATA", "")):
            if base:
                cands.append(os.path.join(base, "Google", "Chrome", "Application", "chrome.exe"))
    elif sys.platform == "darwin":
        cands.append("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
    else:
        for name in ("google-chrome", "google-chrome-stable", "chromium", "chromium-browser"):
            p = shutil.which(name)
            if p:
                cands.append(p)
    for c in cands:
        if os.path.isfile(c):
            return c
    return None


def read_jobs() -> list[dict]:
    try:
        jobs = json.load(sys.stdin)
    except Exception as e:
        raise SystemExit(f"stdin 不是合法 JSON：{e}")
    if not isinstance(jobs, list):
        raise SystemExit("stdin 必须是 JSON 数组")
    return jobs


# 上游偶发 SSL EOF / 读超时是常态（实测 10 个账号并发查账单就能撞上），
# 单次失败不该让账号当天被判失败，所以请求层统一做退避重试。
NET_RETRIES = 3
NET_BACKOFF = (0.8, 1.8, 3.5)


def _is_transient(exc: BaseException) -> bool:
    """判断异常值不值得重试：连接重置/超时/5xx/429 属于抖动，401/403 不重试。"""
    if isinstance(exc, urllib.error.HTTPError):
        return exc.code >= 500 or exc.code == 429
    return isinstance(exc, (urllib.error.URLError, TimeoutError, OSError))


def _reason(exc: BaseException) -> str:
    """把异常压成一行可读原因（不含 token，便于直接写进签到历史）。"""
    if isinstance(exc, urllib.error.HTTPError):
        text = f"HTTP {exc.code} {exc.reason}"
    else:
        text = str(exc) or type(exc).__name__
    text = re.sub(r"(Bearer\s+)[^\s\"']+", r"\1***", text)
    return (type(exc).__name__ + ": " + text)[:160]


def http_json(url: str, headers: dict, timeout: int = 20, retries: int = NET_RETRIES) -> dict:
    """带退避重试的 GET + JSON 解析。"""
    last: BaseException | None = None
    for attempt in range(max(1, retries)):
        try:
            req = urllib.request.Request(url, headers=headers)
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                return json.loads(resp.read().decode())
        except Exception as e:
            last = e
            if not _is_transient(e) or attempt + 1 >= retries:
                raise
            wait = NET_BACKOFF[min(attempt, len(NET_BACKOFF) - 1)]
            log(f"  网络抖动（{_reason(e)}），{wait:.1f}s 后重试 {attempt + 2}/{retries}")
            time.sleep(wait)
    raise last  # pragma: no cover


def launch_browser(p, chrome, launch_args, retries: int = 2):
    """启动浏览器；失败时重试一次（残留的 Chrome 进程偶发会导致首次启动失败）。"""
    last: BaseException | None = None
    for attempt in range(max(1, retries)):
        try:
            return p.chromium.launch(headless=False, executable_path=chrome, args=launch_args)
        except Exception as e:
            last = e
            if attempt + 1 >= retries:
                break
            log(f"  浏览器启动失败（{_reason(e)}），3 秒后重试一次")
            time.sleep(3)
    raise last  # pragma: no cover

def api_check(token: str) -> dict:
    """用 token 查 setting_info 的 daily_point_claim（不经浏览器）。"""
    h = {"Authorization": "Bearer " + token, "Accept": "application/json",
         "X-Client-Platform": "desktop-windows", "X-Client-Version": "v1.0.0",
         "X-Raccoon-Language": "zh"}
    data = (http_json(API_SETTING, h, timeout=20) or {}).get("data") or {}
    return data.get("daily_point_claim") or {}


def result(job_id: str, status: str, granted=0, detail: str = "") -> dict:
    return {"id": job_id, "status": status, "granted": granted, "detail": detail}


def emit(res: dict) -> None:
    print("XHX_RESULT " + json.dumps(res, ensure_ascii=False), flush=True)


def drag_slider(page) -> bool:
    import random
    try:
        page.wait_for_selector(SLIDER_HANDLE, timeout=8000)
    except Exception:
        return False
    hb = page.query_selector(SLIDER_HANDLE).bounding_box()
    tb = page.query_selector(SLIDER_TRACK).bounding_box()
    if not hb or not tb:
        return False
    sx = hb["x"] + hb["width"] / 2
    sy = hb["y"] + hb["height"] / 2
    target_x = tb["x"] + tb["width"] - hb["width"] / 2
    page.mouse.move(sx, sy)
    page.mouse.down()
    # 稍微带点人为抖动（阿里云对过于笔直的轨迹有风控）
    steps = 22 + random.randint(0, 10)
    for k in range(1, steps + 1):
        frac = k / steps
        x = sx + (target_x - sx) * frac
        y = sy + random.uniform(-1.2, 1.2)
        page.mouse.move(x, y)
        time.sleep(random.uniform(0.012, 0.035))
    page.mouse.move(target_x, sy)
    page.mouse.up()
    return True


def dismiss_popups(page) -> None:
    """关掉所有引导/更新弹窗（可能好几个，文案都是「我知道了」）。"""
    for _ in range(6):
        try:
            el = page.locator('text="我知道了"').first
            if not el.is_visible():
                break
            el.click(timeout=1500)
            page.wait_for_timeout(500)
        except Exception:
            break


def click_claim(page) -> bool:
    # 按钮可能被浮层/引导遮住，force 点击直接作用在元素上
    try:
        page.get_by_text("领取积分", exact=True).first.click(timeout=3000, force=True)
        return True
    except Exception:
        pass
    try:
        r = page.evaluate(
            "()=>{const bs=[...document.querySelectorAll('button')];"
            " const e=bs.find(x=>(x.innerText||'').trim()==='领取积分'); if(e){e.click(); return true;} return false;}")
        return bool(r)
    except Exception:
        return False


def claim_one(browser, job: dict, ua: str) -> dict:
    """在浏览器里给一个账号领积分；返回结果字典。"""
    access = job["access_token"]
    refresh = job.get("refresh_token") or ""
    jid = job["id"]
    tag = f"[{jid} {mask_phone(job.get('phone', ''))}]"
    calls = []

    def on_response(resp):
        if "daily-claim" in resp.url:
            try:
                body = resp.text()
            except Exception:
                body = ""
            calls.append({"url": resp.url, "status": resp.status, "body": body[:600]})

    ctx = browser.new_context(viewport={"width": 1400, "height": 950}, locale="zh-CN", user_agent=ua)
    ctx.add_cookies([{"name": "raccoon_token", "value": access, "domain": ".xiaohuanxiong.com", "path": "/"}])
    if refresh:
        ctx.add_cookies([{"name": "raccoon_refresh_token", "value": refresh,
                          "domain": ".xiaohuanxiong.com", "path": "/"}])
    page = ctx.new_page()
    page.add_init_script("Object.defineProperty(navigator,'webdriver',{get:()=>undefined});")
    page.on("response", on_response)
    try:
        # 打开首页偶发超时 / 连接重置，重试一次再放弃。
        for nav_try in range(2):
            try:
                page.goto(ORIGIN + "/work/home", wait_until="domcontentloaded", timeout=60000)
                break
            except Exception as e:
                if nav_try + 1 >= 2:
                    raise
                log(f"  {tag} 打开首页失败（{_reason(e)}），3 秒后重试一次")
                time.sleep(3)
        # 「今日积分待领取」弹窗是异步渲染的（要等用户设置接口回来才出现），
        # 固定等 6 秒经常赶不上，页面里就没有「领取积分」按钮了。
        # 这里显式等按钮出现，最多等 25 秒。
        try:
            page.wait_for_selector("text=领取积分", timeout=25000)
        except Exception:
            pass
        dismiss_popups(page)
        # 关掉可能还开的浮层（按 Esc）
        try:
            page.keyboard.press('Escape')
            page.wait_for_timeout(300)
        except Exception:
            pass
        if "领取积分" not in page.inner_text("body"):
            return result(jid, "no-button", detail=f"页面无领取按钮 url={page.url}")

        for attempt in range(MAX_ATTEMPTS):
            ck = click_claim(page)
            page.wait_for_timeout(2500)
            has_slider = page.query_selector(SLIDER_HANDLE) is not None
            log(f"  {tag} attempt {attempt + 1}: click={ck} slider={has_slider} calls={len(calls)}")
            if has_slider:
                drag_slider(page)
                page.wait_for_timeout(3500)
                for c in calls:
                    if c["status"] == 200 and '"claimed"' in c["body"]:
                        m = re.search(r'"granted_points":\s*(\d+)', c["body"])
                        granted = int(m.group(1)) if m else 0
                        return result(jid, "claimed", granted, detail="claimed")
                # 失败：整页 reload 重来（滑块弹窗/状态会重置，拿新 certifyId）
                page.reload(wait_until="domcontentloaded", timeout=60000)
                page.wait_for_timeout(5000)
                dismiss_popups(page)
            if api_check(access).get("status") == "claimed":
                return result(jid, "claimed", 0, detail="confirm-after")
            page.wait_for_timeout(800)
        return result(jid, "failed", detail="; ".join(f"{c['status']}:{c['body'][:80]}" for c in calls[-3:]))
    finally:
        ctx.close()


def main() -> int:
    ap = argparse.ArgumentParser(description="领小浣熊每日积分（Playwright + 有头 Chrome + 阿里云滑块）")
    ap.add_argument("--stdin", action="store_true", help="从 stdin 读账号清单（JSON 数组）")
    ap.add_argument("--chrome-path", default="", help="Chrome 可执行文件路径（默认自动探测 / XHX_CHROME_PATH）")
    ap.add_argument("--user-agent", default="", help="浏览器 UA（默认按平台取真实桌面 Chrome）")
    args = ap.parse_args()

    jobs = read_jobs()
    ua = args.user_agent or platform_ua()
    results: list[dict] = []
    pending: list[dict] = []
    for job in jobs:
        jid = str(job.get("id", ""))
        try:
            st = api_check(job["access_token"])
        except Exception as e:
            results.append(result(jid, "failed", detail=f"预检失败：{_reason(e)}"))
            log(f"[{jid}] 预检失败：{_reason(e)}")
            continue
        status = st.get("status")
        if status == "claimed":
            results.append(result(jid, "already", detail="claimed"))
        else:
            pending.append(job)

    for res in results:
        emit(res)
    if not pending:
        print("XHX_SUMMARY " + json.dumps({"total": len(jobs), "claimed": 0, "already": len(results),
                                           "failed": 0}), flush=True)
        return 0 if all(r["status"] in ("claimed", "already") for r in results) else 1

    # 有可领账号才启动浏览器；Playwright 延迟导入，--help / 预检不需要它。
    try:
        from playwright.sync_api import sync_playwright
    except ImportError:
        log("环境问题：没有安装 Playwright（pip install playwright）")
        for job in pending:
            emit(result(str(job["id"]), "error", detail="未安装 Playwright"))
        print("XHX_SUMMARY " + json.dumps({"total": len(jobs), "claimed": 0,
                                           "already": len(results), "failed": len(pending)}),
              flush=True)
        return 2

    chrome = find_chrome(args.chrome_path)
    launch_args = ["--disable-blink-features=AutomationControlled"]
    if sys.platform.startswith("linux"):
        launch_args.append("--no-sandbox")
    log(f"启动浏览器：chrome={chrome or '（Playwright 自带）'}")
    try:
        with sync_playwright() as p:
            b = launch_browser(p, chrome, launch_args)
            try:
                log(f"browser: {b.version}")
                for job in pending:
                    # 单个账号出问题不能拖垮整批：异常就地收敛成该账号的失败。
                    try:
                        res = claim_one(b, job, ua)
                    except Exception as e:
                        res = result(str(job["id"]), "error", detail=f"领奖过程异常：{_reason(e)}")
                        log(f"[{job['id']}] 领奖过程异常：{_reason(e)}")
                    results.append(res)
                    emit(res)
                    log(f"[{job['id']}] {res['status']} ({res['detail']})")
                    if res["status"] not in ("claimed", "already"):
                        time.sleep(2)
            finally:
                b.close()
    except Exception as e:
        log(f"环境问题：浏览器启动/运行失败：{_reason(e)}")
        done = {r["id"] for r in results}
        for job in pending:
            if str(job["id"]) not in done:
                r = result(str(job["id"]), "error", detail="浏览器无法启动")
                results.append(r)
                emit(r)

    ok = all(r["status"] in ("claimed", "already") for r in results)
    print("XHX_SUMMARY " + json.dumps({
        "total": len(jobs),
        "claimed": sum(r["status"] == "claimed" for r in results),
        "already": sum(r["status"] == "already" for r in results),
        "failed": sum(r["status"] not in ("claimed", "already") for r in results),
    }), flush=True)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
