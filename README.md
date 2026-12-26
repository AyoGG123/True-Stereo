<div align="center">

<img src="assets/banner.jpg" alt="True Stereo Banner" width="100%" />

# True Stereo

**把兩台獨立喇叭，合體成一組「天生就是雙聲道」的 Windows 立體聲系統。**

[![Windows CI](https://github.com/AyoGG123/True-Stereo/actions/workflows/ci.yml/badge.svg)](https://github.com/AyoGG123/True-Stereo/actions/workflows/ci.yml)
[![Latest Release](https://img.shields.io/github/v/release/AyoGG123/True-Stereo?label=Download&color=38BDF8)](https://github.com/AyoGG123/True-Stereo/releases/latest)
[![Rust](https://img.shields.io/badge/Made%20with-Rust-orange?logo=rust)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%20%2F%2011-0078D6?logo=windows)](https://github.com/AyoGG123/True-Stereo)
[![Tests](https://img.shields.io/badge/Unit%20Tests-75%20Passed-22C55E)](#給開發者自己編譯與跑測試)
[![Co-Authored](https://img.shields.io/badge/Co--authored%20with-Gemini%204%20Neon-8B5CF6)](https://github.com/AyoGG123/True-Stereo)
[![License: MIT](https://img.shields.io/badge/License-MIT-38BDF8.svg)](LICENSE)

</div>

---

## 這東西到底幹嘛用的？

如果你手邊有**兩顆獨立的喇叭**（例如兩顆 B&O Beosound A1 透過 USB 接電腦、兩台 USB DAC、甚至一顆有線配一顆藍牙），想讓**左邊那顆只播左聲道、右邊那顆只播右聲道**，在 Windows 上通常會遇到一堆崩潰的鳥事：

- 😫 **開個遊戲或 Chrome 分頁開多一點，記憶體一吃緊就開始「沙沙沙」爆音**
- 😫 **聽歌聽個十幾分鐘，左右兩邊開始越差越遠，甚至出現回音或破音**
- 😫 **電腦休眠醒來、或是 USB 不小心碰掉重插，整個聲音就死掉，每次都要手動點 Refresh / Restart Audio Engine**
- 😫 **設定超複雜，只是想好好聽首歌卻要開一整套專業混音台**

**True Stereo 就是為了解決這些痛點而生的。**  
它用純 **Rust** 直接對接 Windows 底層音訊引擎（WASAPI），整個程式編譯完不到 **5.5 MB**，開起來丟在右下角系統匣，就能讓兩台獨立音訊裝置像原生雙聲道喇叭一樣乖乖運作：**不沙沙聲、不跑拍、不用手動重整、直接用鍵盤音量鍵控制。**

---

## 跟傳統做法差在哪？

| 常見痛點 | 一般虛擬混音台 / 腳本工具 | True Stereo |
| :--- | :--- | :--- |
| **聽久了變平淡／左右不同步** | 過往混音軟體只各自顧自己的緩衝區，忽略兩顆獨立喇叭的硬體喚醒時差與驅動內部緩衝 → 只要錯開 1~5 ms 就會產生**聲學梳狀濾波**，聲音瞬間變小聲、三頻發虛且一直卡住 | **全域絕對時鐘端到端相位鎖定** + **AVX2 向量化 32-tap Kaiser ASRC** + **動態 4–12 ms 等功率 Hann Crossfade 瞬移校正** + **類 CoreAudio 硬體時鐘錨點 DLL（`ExclusiveClockTracker`）** + **三階雙聲道管線對稱鎖定（`OutputModeTier`）**，即使遭遇遊戲反作弊（EAC）等瞬時系統卡頓也能自動重建硬體串流並零偏置歸位 |
| **延遲與遊戲體驗** | Shared Mode 混音器強迫鎖在 20~40+ ms 緩衝 | 支援 **WASAPI Exclusive 獨佔超低延遲模式（5 ms 硬體週期 — USB 穩定甜蜜點，避開 `usbaudio.sys` 3 ms 滑移地雷）**，雙 USB 實測端到端延遲穩鎖 **`~26 ms`（極致低延遲）／`~29 ms`（原生平衡）**，比共用模式（`~40.5–44.5 ms`）低約 15 ms，並在連續異常時左右同步安全回退共用低延遲模式 |
| **打遊戲／記憶體吃緊時** | 音訊緩衝被系統塞去硬碟分頁檔（Page Fault）、GC 卡頓，或背景 UI 偷吃 GPU → **沙沙聲／掉幀音** | `VirtualLock` **實體記憶體鎖定** + 無 GC Rust 核心 + `HIGH_PRIORITY_CLASS` + Windows `Pro Audio` 排程 + **系統匣 0% GPU 真休眠** |
| **拔插線／電腦休眠喚醒** | 音訊管線直接卡死，必須打開介面手動按 Refresh | **左右獨立自癒狀態機**：拔掉右邊時左邊照播不誤，線插回去自動對齊全域時鐘並平滑淡入接回 |
| **裝置通用性** | 常挑介面或把藍牙誤切成超爛的免持通話音質 | **只要是 Windows 認得的音訊裝置都能組隊**（USB / 3.5mm / HDMI / 藍牙），自動過濾藍牙免持端點；進階面板另附 `0.1 ms` 手動延遲微調 |

---

## 為什麼 True Stereo 聽起來三頻更飽滿？（過往混音軟體沒注意到的盲點）

用過傳統混音軟體把兩顆獨立喇叭湊成左右聲道的人，常常遇過一個超玄的現象：**剛配對好的時候低頻超紮實、人聲超立體，但聽久了（或開個遊戲稍微卡一下），聲音突然「變小聲、變平淡、三頻縮水」，而且從此一直維持那個狀態。**

問題其實出在 **「左右聲學相位錯位」**：
- 兩顆獨立的 USB／藍牙喇叭各自有獨立的石英晶振與硬體中斷節奏。
- 過往的混音軟體就算有做同步，通常也只看「軟體緩衝區裡還剩多少資料」，卻忽略了 **Capture 推送到兩邊喚醒的相位差**，以及 **各裝置 WASAPI 驅動內部的排隊緩衝 (`padding`)**。
- 只要左右喇叭實際發出聲音的時間錯開短短 **1～5 毫秒**，原本在左右正中央重疊的人聲、大鼓與高頻就會在空氣裡互相抵銷（聲學上的**梳狀濾波 Comb Filtering**），聽感立刻發虛、音量掉一截。

**True Stereo 的解法：全域絕對時鐘端到端相位鎖定 (Wall-Clock End-to-End Acoustic Phase Lock)**
- 引擎為每一顆音訊樣本建立統一的高精度絕對時間基準（Windows QPC），直接計算每個聲道從「進入系統」到「離開 WASAPI 緩衝進入喇叭單體」的**真實端到端發聲時刻**：

```math
\text{ExactLatency} = \left(t_{\text{now}} + \frac{\text{padding}}{F_{\text{out}}}\right) - \left(t_{\text{origin}} + \frac{N_{\text{read}}}{F_{\text{in}}}\right)
```

- Capture 鋸齒波、Render 喚醒相位差、兩顆 USB 晶振漂移與 WASAPI 緩衝差異在這個公式裡會**從數學上完全抵銷**。
- 不管聽 1 小時還是 10 小時、就算單邊拔插重連，左右喇叭都會永遠鎖死在同一微秒時間軸上，**三頻從頭到尾都像天生一體的雙聲道喇叭一樣結實立體！**

---

## 內部怎麼跑的？（系統架構圖）

<div align="center">
<img src="assets/architecture.jpg" alt="True Stereo Architecture" width="100%" />
</div>

### 資料流與零爆音管線（GitHub 互動架構圖）

```mermaid
flowchart LR
    Apps["Windows 應用程式\n(MusicBee / Spotify / 遊戲 / 瀏覽器)"] --> VDev["虛擬雙聲道輸入\n(VB-Cable / Voicemeeter Input)"]

    subgraph RT ["True Stereo 即時引擎 (Rust • VirtualLock 實體記憶體鎖定 • MMCSS Pro Audio)"]
        direction LR
        Cap["事件驅動擷取執行緒\n(Direct / Keep-Alive Loopback)"] --> Split["聲道分離矩陣\n(L→L+R / R→L+R / Swap)"]
        Split --> RBL["無鎖 RingBuffer L"]
        Split --> RBR["無鎖 RingBuffer R"]
        RBL --> ASRCL["32-tap Kaiser ASRC L\n+ dt 無關平滑 PI 時鐘鎖定"]
        RBR --> ASRCR["32-tap Kaiser ASRC R\n+ dt 無關平滑 PI 時鐘鎖定"]
        ASRCL --> OutL["獨立輸出執行緒 L\n(WASAPI Exclusive 5ms (IAudioClock DLL) / IAudioClient3)"]
        ASRCR --> OutR["獨立輸出執行緒 R\n(WASAPI Exclusive 5ms (IAudioClock DLL) / IAudioClient3)"]
    end

    VDev --> Cap
    OutL --> DevL["左聲道喇叭\n(例如 A1 LEFT)"]
    OutR --> DevR["右聲道喇叭\n(例如 A1 RIGHT)"]

    Hotplug["熱插拔 & 休眠喚醒監聽\n(IMMNotificationClient + WM_POWERBROADCAST)"] -. "單邊斷線自動恢復\n零手動 Refresh" .-> RT
```

### 左右獨立「免 Refresh」自癒流程

```mermaid
stateDiagram-v2
    [*] --> 搜尋設備中: 啟動 / 自動比對 ID 與名稱
    搜尋設備中 --> 初始化串流: 偵測到設備上線
    初始化串流 --> 時鐘鎖定中: 開啟 WASAPI 低延遲事件串流
    時鐘鎖定中 --> 正常運作中: 預填安全水位 + 8ms 消爆音淡入
    正常運作中 --> 自動重連恢復中: 硬體 DMA 漏幀 / USB 拔除 / 藍牙斷線 / 電腦休眠喚醒
    自動重連恢復中 --> 搜尋設備中: 僅釋放異常端（另一聲道持續播放不中斷）
```

---

## 3 分鐘上手教學（免編譯、開箱即用）

### 步驟 0：直接下載執行檔
不需要自己裝 Rust 或編譯！直接前往 [**GitHub Releases 頁面**](https://github.com/AyoGG123/True-Stereo/releases/latest) 下載單一檔案 **`true-stereo.exe`**（約 5 MB），雙擊就能直接跑。

### 事前準備
- **系統**：Windows 10 / Windows 11 (64-bit)
- **一個虛擬音訊端點**：電腦上只要有 **VB-Cable** 或 **Voicemeeter VAIO** 的虛擬音訊驅動即可（**不需要**開啟 Voicemeeter 主程式，開著反而會獨佔喇叭！）。

### 開始使用
1. **設好系統預設輸出**：在 Windows 音效設定中，把虛擬端點（例如 `CABLE Input` 或 `Voicemeeter Input`）設為**預設播放裝置**（你也可以直接把它改名為 `True Stereo`，看起來最爽）。
2. **關掉舊的混音程式**：如果原本有開 Voicemeeter 主程式，請先退出，把兩顆實體喇叭的控制權交給 True Stereo。
3. **打開 `true-stereo.exe`**：
   - 第一次啟動會自動偵測虛擬輸入與名稱含 `LEFT` / `RIGHT` 的設備。
   - 按一下「**對齊左右硬體音量**」，確保兩顆喇叭出力完全一致（也可搭配勾選「**連動左右硬體音量**」拖曳滑桿同步微調）。
   - 點開下方「**測試功能面板**」，可用「**左右輪流**」確認左耳只出左邊、右耳只出右邊，或用「**單聲道粉紅噪音 (相位照妖鏡)**」搭配單邊卡頓壓測按鈕檢驗相位鎖定與自動恢復表現。
4. **關掉視窗丟背景**：按右上角 `X` 會自動縮小到右下角系統匣安靜運作，平時直接用鍵盤音量鍵或 Windows 音量滑桿控制就好！

> **有線 vs 藍牙小提醒**：  
> - **雙 USB / 有線設備**：延遲偏移維持預設 **`0.0 ms`** 就好（零額外開銷直通）。  
> - **藍牙喇叭或跨介面混搭**：點開下方「**進階微調與系統設定**」，可以用 `0.1 ms` 精度微調單邊延遲把聲音完全對齊。

---

## 給開發者：自己編譯與跑測試

環境需求：Rust (`stable-x86_64-pc-windows-msvc`) + Visual Studio C++ Build Tools。

```powershell
# 執行全部 75 項核心單元測試（含 AVX2+FMA 動態 ASRC、Catmull-Rom 分數延遲、無鎖 AtomicAdaptiveHeadroom、WASAPI 未對齊/I24、NULL PCWSTR 防護、dt 無關平滑 PI 與百萬樣本壓測）
cargo test

# 編譯最佳化 Release 單一執行檔（輸出於 target\release\true-stereo.exe）
cargo build --release

# CLI 診斷：列出目前 Windows 所有作用中的音訊設備與傳輸類型
cargo run -- --list-devices

# CLI 診斷：預設 8 秒共用模式實機管線探測（檢查 VirtualLock、延遲、ASRC 漂移與欠載次數）
cargo run -- --probe-engine

# CLI 診斷：獨佔超低延遲 + 單邊卡頓注入壓測（支援 --inject-side left|right 與 --duration N）
cargo run -- --probe-engine --exclusive --ultra-low --inject-stall 10,25
```

### 專案目錄導覽

```text
src/
├── main.rs               # 進入點與 CLI 診斷指令（含 --probe-engine 壓測參數）
├── config.rs             # TOML 設定檔持久化與 Windows 開機自啟
├── audio/
│   ├── diag.rs           # 非阻塞滾動事件診斷日誌（events.log，上限 512 KB 自動輪替）
│   ├── realtime.rs       # VirtualLock 鎖定實體 RAM、無鎖 SPSC RingBuffer、MMCSS Pro Audio、Acquire/Release 原子指標
│   ├── asrc.rs           # 32-tap Kaiser 多相 Sinc 動態重取樣器 + dt 無關平滑 PI 時鐘漂移鎖定
│   ├── dsp.rs            # 聲道分離矩陣、Cosine 消爆音、動態 4–12 ms Crossfade、平滑增益、0.1ms 分數延遲線
│   ├── wasapi.rs         # WASAPI Exclusive 5 ms + OutputModeTier + IAudioClock、IAudioClient3 低延遲、Keep-Alive Loopback
│   ├── hotplug.rs        # IMMNotificationClient 熱插拔與 WM_POWERBROADCAST 休眠監聽
│   └── engine.rs         # 左右獨立即時串流、ExclusiveClockTracker、CapturePeriodTracker、DmaResetStormTracker / StreamHealthWatchdog
└── ui/
    ├── tray.rs           # 原生 Win32 HWND 系統匣與右鍵選單
    └── window.rs         # egui 繁體中文控制介面與即時遙測儀表
```

---

## 致謝與開發協作

本專案由 **AyoGG123** 發起設計與實機調校，並與 **Gemini 4 Neon** 共同協作完成核心即時音訊引擎、全域絕對時鐘相位鎖定演算法、單元測試與介面開發。

---

## License

本專案採用 [MIT License](LICENSE) 授權，歡迎自由使用、修改與分享。
