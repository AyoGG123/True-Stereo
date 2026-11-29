<div align="center">

<img src="assets/banner.jpg" alt="True Stereo Banner" width="100%" />

# True Stereo

**把兩台獨立喇叭，合體成一組「天生就是雙聲道」的 Windows 立體聲系統。**

[![Windows CI](https://github.com/AyoGG123/True-Stereo/actions/workflows/ci.yml/badge.svg)](https://github.com/AyoGG123/True-Stereo/actions/workflows/ci.yml)
[![Rust](https://img.shields.io/badge/Made%20with-Rust-orange?logo=rust)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%20%2F%2011-0078D6?logo=windows)](https://github.com/AyoGG123/True-Stereo)
[![Tests](https://img.shields.io/badge/Unit%20Tests-21%20Passed-22C55E)](#給開發者自己編譯與跑測試)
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
| **記憶體吃緊時** | 音訊緩衝被系統塞去硬碟分頁檔（Page Fault）或 GC 卡頓 → **出現沙沙聲／爆音** | 啟動時用 `VirtualLock` 把音訊記憶體**鎖死在實體 RAM** + 無 GC Rust 核心 + Windows `Pro Audio` 最高排程優先權 |
| **聽久了左右不同步** | 兩顆獨立喇叭各自有獨立石英晶振，時間久了必然漂移 → **破音／相位跑掉** | 內建 **32-tap Kaiser 發燒級動態重取樣器 (ASRC)** + 閉迴路時鐘鎖定，實測左右緩衝同步誤差 **< 0.01 ms**、**0 欠載** |
| **拔插線／電腦休眠喚醒** | 音訊管線直接卡死，必須打開介面手動按 Refresh | **左右獨立自癒狀態機**：拔掉右邊時左邊照播不誤，線插回去自動平滑淡入接回 |
| **裝置通用性** | 常挑介面或把藍牙誤切成超爛的免持通話音質 | **只要是 Windows 認得的音訊裝置都能組隊**（USB / 3.5mm / HDMI / 藍牙），自動過濾藍牙免持端點；進階面板另附 `0.1 ms` 手動延遲微調 |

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
        RBL --> ASRCL["32-tap Kaiser ASRC L\n+ PI 時鐘漂移鎖定"]
        RBR --> ASRCR["32-tap Kaiser ASRC R\n+ PI 時鐘漂移鎖定"]
        ASRCL --> OutL["獨立輸出執行緒 L\n(IAudioClient3 低延遲)"]
        ASRCR --> OutR["獨立輸出執行緒 R\n(IAudioClient3 低延遲)"]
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
    時鐘鎖定中 --> 正常運作中: 預填安全水位 + 18ms 消爆音淡入
    正常運作中 --> 自動重連恢復中: USB 拔除 / 藍牙斷線 / 電腦休眠喚醒
    自動重連恢復中 --> 搜尋設備中: 僅釋放異常端（另一聲道持續播放不中斷）
```

---

## 3 分鐘上手教學

### 事前準備
- **系統**：Windows 10 / Windows 11 (64-bit)
- **一個虛擬音訊端點**：電腦上只要有 **VB-Cable** 或 **Voicemeeter VAIO** 的虛擬音訊驅動即可（**不需要**開啟 Voicemeeter 主程式，開著反而會獨佔喇叭！）。

### 開始使用
1. **設好系統預設輸出**：在 Windows 音效設定中，把虛擬端點（例如 `CABLE Input` 或 `Voicemeeter Input`）設為**預設播放裝置**（你也可以直接把它改名為 `True Stereo`，看起來最爽）。
2. **關掉舊的混音程式**：如果原本有開 Voicemeeter 主程式，請先退出，把兩顆實體喇叭的控制權交給 True Stereo。
3. **打開 `true-stereo.exe`**：
   - 第一次啟動會自動偵測虛擬輸入與名稱含 `LEFT` / `RIGHT` 的設備。
   - 按一下「**對齊左右硬體音量至 100%**」，確保兩顆喇叭出力完全一致。
   - 按一下內建的「**左右輪流校驗**」測試音，確認左耳只出左邊、右耳只出右邊。
4. **關掉視窗丟背景**：按右上角 `X` 會自動縮小到右下角系統匣安靜運作，平時直接用鍵盤音量鍵或 Windows 音量滑桿控制就好！

> **有線 vs 藍牙小提醒**：  
> - **雙 USB / 有線設備**：延遲偏移維持預設 **`0.0 ms`** 就好（零額外開銷直通）。  
> - **藍牙喇叭或跨介面混搭**：點開下方「**進階微調與系統設定**」，可以用 `0.1 ms` 精度微調單邊延遲把聲音完全對齊。

---

## 給開發者：自己編譯與跑測試

環境需求：Rust (`stable-x86_64-pc-windows-msvc`) + Visual Studio C++ Build Tools。

```powershell
# 執行全部 21 項核心單元測試（含雙執行緒百萬樣本併發壓測與 ASRC 音質測試）
cargo test

# 編譯最佳化 Release 單一執行檔（輸出於 target\release\true-stereo.exe）
cargo build --release

# CLI 診斷：列出目前 Windows 所有作用中的音訊設備與傳輸類型
cargo run -- --list-devices

# CLI 診斷：執行 4 秒實機管線探測（檢查 VirtualLock、延遲、ASRC 漂移與欠載次數）
cargo run -- --probe-engine
```

### 專案目錄導覽

```text
src/
├── main.rs               # 進入點與 CLI 診斷指令
├── config.rs             # TOML 設定檔持久化與 Windows 開機自啟
├── audio/
│   ├── realtime.rs       # VirtualLock 鎖定實體 RAM、無鎖 SPSC RingBuffer、MMCSS Pro Audio
│   ├── asrc.rs           # 32-tap Kaiser 多相 Sinc 動態重取樣器 + PI 時鐘漂移鎖定
│   ├── dsp.rs            # 聲道分離矩陣、Cosine 消爆音、平滑增益、0.1ms 分數延遲線
│   ├── wasapi.rs         # IAudioClient3 低延遲、事件驅動 Keep-Alive Loopback、裝置分類
│   ├── hotplug.rs        # IMMNotificationClient 熱插拔與 WM_POWERBROADCAST 休眠監聽
│   └── engine.rs         # 左右完全獨立的即時串流執行緒與自動恢復狀態機
└── ui/
    ├── tray.rs           # 原生 Win32 HWND 系統匣與右鍵選單
    └── window.rs         # egui 繁體中文控制介面與即時遙測儀表
```

---

## License

本專案採用 [MIT License](LICENSE) 授權，歡迎自由使用、修改與分享。
