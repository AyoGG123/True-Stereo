# True Stereo

**True Stereo** 是一款以 **Rust** 打造的 Windows 原生級雙音訊設備立體聲聚合引擎，能將兩台獨立的音訊輸出裝置（例如兩顆透過 USB 連接的 `A1 LEFT` 與 `A1 RIGHT`、雙 USB DAC、有線喇叭、藍牙喇叭，或跨介面混搭）無縫整合成一組如天生雙聲道般運作的立體聲系統。

---

## 核心特性

- **零沙沙聲抗記憶體吃緊架構**：
  - 純 Rust 無 GC 即時音訊管線，音訊回呼內零 Heap 配置、零 Mutex 鎖定。
  - 啟動時透過 Win32 `VirtualLock` 將無鎖 SPSC Ring Buffer、32-tap 濾波表與工作緩衝區鎖定於實體 RAM 中，即使系統記憶體吃緊開始換頁也絕不發生 Hard Page Fault 爆音。
  - 所有音訊執行緒註冊 Windows **MMCSS (`Pro Audio` / `AVRT_PRIORITY_CRITICAL`)** 與 1ms 高精度計時器。
- **發燒級 32-tap Kaiser Sinc 動態 ASRC + PI 時鐘同步**：
  - 兩台獨立 USB / 藍牙裝置各自擁有獨立石英晶振；透過中點緩衝量測 + PI 閉迴路控制器動態微調重取樣倍率（典型 `±10 ppm`），長時間連續播放依然相位鎖定、零漂移、零欠載。
  - 32-tap Kaiser 多相濾波器（`β = 9.0`，阻帶衰減 > 95 dB，實測 SNR > 80 dB），完整對應 24-bit Hi-Res 音樂播放。
- **全裝置通用 + 自適應低延遲**：
  - 自動偵測 USB / 有線 / 藍牙 / 虛擬裝置，自動過濾低音質藍牙 Hands-Free (HFP) 端點。
  - USB / 有線設備自動啟用 `IAudioClient3` 低延遲共享模式與 `0.0 ms` 零開銷直通延遲線；進階收合區另提供 `0.1 ms` 精度手動延遲補償供藍牙或混搭設備微調。
- **免手動 Refresh 全自動自癒**：
  - 透過 `IMMNotificationClient` 與 `WM_POWERBROADCAST` 即時監聽裝置插拔、取樣率變更與系統休眠喚醒。
  - 左右聲道採完全獨立執行緒與容錯狀態機：拔掉單邊裝置時另一邊不受影響，插回即自動恢復並套用 18ms Cosine 消爆音淡入。
- **極簡輕量常駐體驗**：
  - 編譯為單一 ~5 MB 原生執行檔，內建繁體中文介面、系統匣常駐、一鍵對齊左右硬體音量、內建左右聲道測試音與開機自動啟動。

---

## 系統需求與使用方式

- **作業系統**：Windows 10 / Windows 11 (x64)
- **虛擬音訊來源**：需搭配一組 Windows 虛擬音訊端點（例如已安裝的 **VB-Cable** 或 **Voicemeeter VAIO** 虛擬驅動，無需開啟 Voicemeeter 主程式）。

### 快速上手
1. 在 Windows 音效設定中將虛擬播放端點（如 `CABLE Input` 或 `Voicemeeter Input`）設為預設播放裝置（可依喜好改名為 `True Stereo`）。
2. 若曾開啟 Voicemeeter 主程式，請先將其關閉以釋放實體喇叭的獨佔鎖定。
3. 啟動 `true-stereo.exe`，選擇（或自動辨識）虛擬輸入來源、`LEFT` 與 `RIGHT` 實體裝置。
4. 建議點選一次「**對齊左右硬體音量至 100%**」並使用內建「**左右輪流校驗**」確認聲道分離；之後關閉視窗即縮小至系統匣常駐運作。

---

## 從原始碼建置與測試

需要安裝 Rust (`stable-x86_64-pc-windows-msvc`) 與 Visual Studio C++ Build Tools：

```powershell
# 執行完整單元測試（21 項核心測試）
cargo test

# 建置最佳化 Release 執行檔（輸出於 target\release\true-stereo.exe）
cargo build --release

# 列出目前 Windows 作用中的音訊端點（CLI 診斷）
cargo run -- --list-devices

# 執行 4 秒實機音訊管線與記憶體鎖定診斷
cargo run -- --probe-engine
```

---

## 專案架構

```text
src/
├── main.rs               # 程式進入點與 CLI 診斷指令
├── config.rs             # TOML 設定持久化與 Windows 開機自啟
├── audio/
│   ├── realtime.rs       # VirtualLock 鎖定記憶體、無鎖 SPSC RingBuffer、MMCSS Pro Audio
│   ├── asrc.rs           # 32-tap Kaiser 多相 Sinc ASRC + PI 時鐘漂移控制器
│   ├── dsp.rs            # 聲道分離矩陣、Cosine 消爆音、平滑增益與分數延遲線
│   ├── wasapi.rs         # WASAPI IAudioClient3 低延遲、事件驅動 Keep-Alive Loopback、裝置分類
│   ├── hotplug.rs        # IMMNotificationClient 熱插拔與 WM_POWERBROADCAST 休眠監聽
│   └── engine.rs         # 獨立左右聲道串流引擎與自動自癒狀態機
└── ui/
    ├── tray.rs           # 原生 Win32 HWND 系統匣與右鍵選單
    └── window.rs         # egui 繁體中文控制介面與即時遙測儀表
```
