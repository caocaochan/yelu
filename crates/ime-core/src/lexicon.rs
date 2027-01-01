//! Built-in seed Simplified Chinese + English + Bilingual lexicon & N-gram transitions,
//! plus clean loaders for external TSV / Rime YAML / mozillazg dictionaries.

use std::fs;
use std::io;
use std::path::Path;

use crate::lm::StaticNgramLm;
use crate::trie::{EnglishTrie, PinyinLexicon};

/// Populate a `PinyinLexicon`, `EnglishTrie`, and `StaticNgramLm` with a curated
/// Simplified Chinese + English + code-switching seed vocabulary so the engine is
/// immediately usable and testable with zero external downloads.
pub fn load_builtin_seed(
    zh: &mut PinyinLexicon,
    en: &mut EnglishTrie,
    lm: &mut StaticNgramLm,
) {
    // --- 1. High-frequency Simplified Chinese characters & common phrases ---
    const ZH_SEED: &[(&str, &str, f32)] = &[
        // Single characters (core coverage)
        ("wo", "我", -1.1), ("ni", "你", -1.2), ("ta", "他", -1.4), ("ta", "她", -1.6), ("ta", "它", -2.1),
        ("de", "的", -0.8), ("de", "得", -2.4), ("de", "地", -2.5),
        ("le", "了", -1.0), ("shi", "是", -0.9), ("shi", "事", -2.3), ("shi", "时", -2.4), ("shi", "市", -2.8),
        ("bu", "不", -1.1), ("zai", "在", -1.2), ("zai", "再", -2.0),
        ("you", "有", -1.2), ("you", "又", -2.5), ("you", "右", -3.1),
        ("he", "和", -1.4), ("he", "喝", -2.7), ("he", "合", -2.9),
        ("ren", "人", -1.5), ("zhe", "这", -1.3), ("na", "那", -1.6), ("na", "哪", -2.1), ("na", "拿", -2.8),
        ("ge", "个", -1.3), ("yi", "一", -1.0), ("yi", "已", -2.6), ("yi", "以", -2.4), ("yi", "意", -2.8),
        ("er", "二", -2.2), ("san", "三", -2.3), ("si", "四", -2.4), ("wu", "五", -2.5), ("liu", "六", -2.6),
        ("qi", "七", -2.7), ("ba", "八", -2.7), ("ba", "把", -1.6), ("ba", "吧", -1.9),
        ("jiu", "就", -1.3), ("jiu", "九", -2.8), ("jiu", "旧", -3.1),
        ("shi", "十", -2.5), ("ling", "零", -3.0),
        ("dou", "都", -1.5), ("ye", "也", -1.5), ("hai", "还", -1.6), ("hen", "很", -1.6),
        ("yao", "要", -1.5), ("hui", "会", -1.5), ("neng", "能", -1.6), ("ke", "可", -1.9),
        ("dao", "到", -1.6), ("qu", "去", -1.6), ("lai", "来", -1.6), ("shang", "上", -1.7), ("xia", "下", -1.7),
        ("zhong", "中", -1.7), ("da", "大", -1.6), ("xiao", "小", -1.8), ("duo", "多", -1.8), ("shao", "少", -2.2),
        ("hao", "好", -1.4), ("hao", "号", -2.5), ("zhen", "真", -2.1), ("tai", "太", -2.0),
        ("shuo", "说", -1.6), ("kan", "看", -1.6), ("ting", "听", -2.1), ("xie", "写", -1.9), ("xie", "些", -2.2),
        ("zuo", "做", -1.7), ("zuo", "坐", -2.8), ("zuo", "左", -3.0),
        ("xiang", "想", -1.6), ("xiang", "像", -2.5), ("xiang", "向", -2.6),
        ("gei", "给", -1.7), ("rang", "让", -1.9), ("yong", "用", -1.8), ("zhao", "找", -2.2),
        ("gang", "刚", -2.1), ("cai", "才", -2.0), ("xian", "先", -1.9), ("hou", "后", -2.0),
        ("mei", "没", -1.5), ("mei", "每", -2.2), ("mei", "美", -2.6),
        ("ma", "吗", -1.7), ("ne", "呢", -1.9), ("a", "啊", -1.8), ("o", "哦", -2.4), ("en", "嗯", -2.2),
        ("men", "们", -1.8), ("tian", "天", -1.9), ("nian", "年", -2.0), ("yue", "月", -2.1), ("ri", "日", -2.4),
        ("dian", "点", -1.9), ("fen", "分", -2.2), ("miao", "秒", -2.9),
        ("wan", "完", -2.1), ("wan", "晚", -2.4), ("wan", "玩", -2.6),
        ("kai", "开", -1.9), ("guan", "关", -2.2), ("pao", "跑", -2.4), ("gai", "改", -2.2),
        ("jia", "加", -2.1), ("jia", "家", -2.0), ("jian", "见", -2.2), ("jian", "建", -2.4),
        ("fa", "发", -1.9), ("shou", "收", -2.3), ("song", "送", -2.4), ("mai", "买", -2.3), ("mai", "卖", -2.6),
        ("chi", "吃", -2.1), ("fan", "饭", -2.3), ("shui", "水", -2.3), ("shui", "睡", -2.5),
        ("xin", "新", -2.0), ("xin", "心", -2.3), ("kuai", "快", -2.0), ("man", "慢", -2.5),
        ("dui", "对", -1.7), ("cuo", "错", -2.3), ("bang", "帮", -2.1), ("wen", "问", -2.2),
        ("ti", "提", -2.2), ("ti", "题", -2.5), ("ci", "次", -2.2), ("bian", "边", -2.4),
        ("li", "里", -1.8), ("wai", "外", -2.4), ("qian", "前", -2.0), ("qian", "钱", -2.3),
        ("zou", "走", -2.1), ("hui", "回", -2.1), ("jin", "进", -2.2), ("chu", "出", -2.0),
        ("guo", "过", -1.7), ("guo", "国", -2.1), ("zhe", "着", -1.8),
        ("bi", "比", -2.1), ("geng", "更", -1.9), ("zui", "最", -1.8), ("ting", "挺", -2.3),
        ("ba", "吧", -1.9), ("de", "的", -0.8), ("wei", "为", -1.9), ("yin", "因", -2.3),
        ("suo", "所", -2.2), ("dan", "但", -2.0), ("ru", "如", -2.2), ("yu", "与", -2.4),
        ("ji", "机", -2.2), ("ji", "几", -2.1), ("ji", "记", -2.4), ("ji", "级", -2.7),
        ("hua", "话", -2.2), ("zi", "字", -2.2), ("ci", "词", -2.4), ("ju", "句", -2.5),
        ("lv", "绿", -2.7), ("nv", "女", -2.3), ("nan", "男", -2.4), ("nan", "难", -2.3),
        ("che", "车", -2.3), ("lu", "路", -2.4), ("shu", "书", -2.3), ("shu", "数", -2.4),

        // Core multi-character phrases (everyday, work, conversational)
        ("ni hao", "你好", -1.0), ("nin hao", "您好", -2.1), ("xie xie", "谢谢", -1.2),
        ("bu ke qi", "不客气", -2.0), ("dui bu qi", "对不起", -1.9), ("mei guan xi", "没关系", -1.9),
        ("wo men", "我们", -1.0), ("ni men", "你们", -1.5), ("ta men", "他们", -1.4), ("da jia", "大家", -1.5),
        ("zi ji", "自己", -1.5), ("bie ren", "别人", -2.1),
        ("shen me", "什么", -1.1), ("zen me", "怎么", -1.2), ("zen me yang", "怎么样", -1.8),
        ("wei shen me", "为什么", -1.5), ("na li", "哪里", -2.0), ("duo shao", "多少", -1.8),
        ("zhe ge", "这个", -1.0), ("na ge", "那个", -1.2), ("zhe xie", "这些", -1.7), ("na xie", "那些", -1.9),
        ("zhe yang", "这样", -1.6), ("na yang", "那样", -1.9), ("zhe li", "这里", -1.7), ("na li", "那里", -1.9),
        ("yi ge", "一个", -1.0), ("yi xie", "一些", -1.5), ("yi dian", "一点", -1.7), ("yi xia", "一下", -1.3),
        ("yi qi", "一起", -1.5), ("yi jing", "已经", -1.4), ("yi zhi", "一直", -1.7), ("yi ban", "一般", -1.9),
        ("yi ding", "一定", -1.7), ("yi yang", "一样", -1.7),
        ("ke yi", "可以", -1.1), ("bu ke yi", "不可以", -2.2), ("ying gai", "应该", -1.5),
        ("ke neng", "可能", -1.4), ("xu yao", "需要", -1.4), ("bi xu", "必须", -1.9),
        ("zhi dao", "知道", -1.3), ("bu zhi dao", "不知道", -1.6), ("jue de", "觉得", -1.4),
        ("ren wei", "认为", -1.9), ("xi wang", "希望", -1.7), ("xi huan", "喜欢", -1.6),
        ("ming bai", "明白", -1.9), ("li jie", "理解", -2.0), ("ji de", "记得", -2.0), ("wang ji", "忘记", -2.3),
        ("jin tian", "今天", -1.2), ("ming tian", "明天", -1.3), ("zuo tian", "昨天", -1.6),
        ("hou tian", "后天", -2.2), ("xian zai", "现在", -1.2), ("gang cai", "刚才", -1.8),
        ("gang gang", "刚刚", -1.8), ("ma shang", "马上", -1.8), ("yi hou", "以后", -1.8), ("zhi qian", "之前", -1.7),
        ("shi hou", "时候", -1.4), ("shi jian", "时间", -1.4), ("zao shang", "早上", -1.9),
        ("zhong wu", "中午", -2.0), ("xia wu", "下午", -1.7), ("wan shang", "晚上", -1.6),
        ("zhou mo", "周末", -2.0), ("xing qi", "星期", -2.2),
        ("tian qi", "天气", -1.8), ("zhen hao", "真好", -2.1), ("bu cuo", "不错", -1.6),
        ("hen hao", "很好", -1.6), ("tai hao le", "太好了", -2.0), ("mei wen ti", "没问题", -1.5),
        ("hao de", "好的", -1.2), ("xing ba", "行吧", -2.3), ("sui bian", "随便", -2.2),
        ("shi jie", "世界", -1.6), ("zhong guo", "中国", -1.5), ("bei jing", "北京", -1.9), ("shang hai", "上海", -1.9),
        ("gong si", "公司", -1.5), ("gong zuo", "工作", -1.4), ("xue xi", "学习", -1.6), ("sheng huo", "生活", -1.7),
        ("kai hui", "开会", -1.8), ("shang ban", "上班", -1.8), ("xia ban", "下班", -1.8), ("jia ban", "加班", -2.0),
        ("chi fan", "吃饭", -1.7), ("he shui", "喝水", -2.2), ("shui jiao", "睡觉", -2.0), ("hui jia", "回家", -1.8),
        ("peng you", "朋友", -1.6), ("tong shi", "同事", -1.9), ("lao ban", "老板", -2.0), ("lao shi", "老师", -1.8),
        ("wen ti", "问题", -1.2), ("jie jue", "解决", -1.5), ("fang an", "方案", -1.7), ("fang fa", "方法", -1.7),
        ("ji hua", "计划", -1.8), ("xiang mu", "项目", -1.5), ("ren wu", "任务", -1.8), ("xu qiu", "需求", -1.8),
        ("gong neng", "功能", -1.5), ("xing neng", "性能", -1.6), ("xiao lv", "效率", -1.9), ("su du", "速度", -1.8),
        ("xi tong", "系统", -1.5), ("cheng xu", "程序", -1.7), ("dai ma", "代码", -1.4), ("ruan jian", "软件", -1.7),
        ("ying jian", "硬件", -2.0), ("shu ju", "数据", -1.5), ("mo xing", "模型", -1.5), ("xun lian", "训练", -1.7),
        ("ce shi", "测试", -1.5), ("tiao shi", "调试", -2.0), ("bu shu", "部署", -1.9), ("fa bu", "发布", -1.8),
        ("geng xin", "更新", -1.7), ("an zhuang", "安装", -1.7), ("pei zhi", "配置", -1.8), ("she zhi", "设置", -1.7),
        ("shu ru fa", "输入法", -1.5), ("pin yin", "拼音", -1.6), ("han zi", "汉字", -1.9), ("ci ku", "词库", -2.0),
        ("yu ce", "预测", -1.8), ("lian xiang", "联想", -1.9), ("hou xuan", "候选", -2.0), ("yan chi", "延迟", -1.9),
        ("nei cun", "内存", -1.8), ("dian nao", "电脑", -1.7), ("shou ji", "手机", -1.6), ("jian pan", "键盘", -1.8),
        ("jie mian", "界面", -1.8), ("ti yan", "体验", -1.7), ("yong hu", "用户", -1.6), ("ban ben", "版本", -1.7),
        ("wen jian", "文件", -1.6), ("mu lu", "目录", -2.0), ("fu wu qi", "服务器", -1.8), ("ke hu duan", "客户端", -1.9),
        ("wang luo", "网络", -1.8), ("ben di", "本地", -1.7), ("yun duan", "云端", -2.1), ("yin si", "隐私", -2.1),
        ("wei ruan", "微软", -1.9), ("sou gou", "搜狗", -2.1), ("zhong wen", "中文", -1.5), ("ying wen", "英文", -1.6),
        ("jian ti", "简体", -2.0), ("fan ti", "繁体", -2.3), ("qie huan", "切换", -1.8), ("shuang yu", "双语", -2.1),
        ("xie wan", "写完", -1.9), ("kan kan", "看看", -1.5), ("shi shi", "试试", -1.7), ("zuo wan", "做完", -1.9),
        ("fa gei", "发给", -1.8), ("gao su", "告诉", -1.7), ("bang wo", "帮我", -1.6), ("bang mang", "帮忙", -1.8),
        ("deng yi xia", "等一下", -1.7), ("xian kan kan", "先看看", -1.9), ("zai shuo", "再说", -1.9),
        ("mei you", "没有", -1.1), ("bu shi", "不是", -1.2), ("hai shi", "还是", -1.3), ("huo zhe", "或者", -1.6),
        ("yin wei", "因为", -1.4), ("suo yi", "所以", -1.4), ("dan shi", "但是", -1.4), ("ru guo", "如果", -1.3),
        ("sui ran", "虽然", -1.7), ("bu guo", "不过", -1.6), ("er qie", "而且", -1.6), ("ran hou", "然后", -1.4),
        ("zui hou", "最后", -1.6), ("shou xian", "首先", -1.8), ("qi shi", "其实", -1.5), ("que shi", "确实", -1.7),
        ("gan jue", "感觉", -1.5), ("hao xiang", "好像", -1.7), ("ying gai", "应该", -1.5), ("da gai", "大概", -1.9),
        ("wan quan", "完全", -1.7), ("fei chang", "非常", -1.5), ("te bie", "特别", -1.6), ("bi jiao", "比较", -1.5),
        ("you dian", "有点", -1.6), ("hen duo", "很多", -1.4), ("tai duo", "太多", -1.9), ("bu duo", "不多", -2.1),
        ("le yi ge", "了一个", -1.6), ("wo gang", "我刚", -1.7), ("ni kan", "你看", -1.8), ("wo men qu", "我们去", -1.9),
        ("you shi jian", "有时间", -1.8), ("qu gong si", "去公司", -1.8), ("gei ni fa", "给你发", -1.9),
        ("zai kan kan", "再看看", -1.9), ("zen me ban", "怎么办", -1.7), ("zen me zuo", "怎么做", -1.8),
        ("zen me xie", "怎么写", -1.8), ("zen me yong", "怎么用", -1.8), ("mei shi", "没事", -1.8),
        ("lv se", "绿色", -2.2), ("nv hai", "女孩", -2.2), ("nan hai", "男孩", -2.3),
        ("biang", "𰻞", -2.0), ("biang", "𰻝", -3.2), ("mian", "面", -1.9),
        ("biang biang mian", "𰻞𰻞面", -1.6),
        ("xiao xi", "消息", -1.7), ("dian hua", "电话", -1.8), ("you jian", "邮件", -1.9), ("wen dang", "文档", -1.7),
        ("tu pian", "图片", -1.9), ("shi pin", "视频", -1.7), ("yin yue", "音乐", -1.9), ("you xi", "游戏", -1.7),
        ("dian ying", "电影", -1.9), ("ka fei", "咖啡", -2.0), ("nai cha", "奶茶", -2.1),
        ("jiu shi", "就是", -1.2), ("hai hao", "还好", -1.9), ("bu xing", "不行", -1.7), ("bu yong", "不用", -1.6),
        ("bu yao", "不要", -1.5), ("bie wang le", "别忘了", -2.0), ("ji de fa", "记得发", -2.2),
    ];

    for &(py, word, lp) in ZH_SEED {
        zh.insert(py, word, lp);
    }

    // --- 2. Common + Technical English words (for seamless ZH↔EN bilingual lattice) ---
    const EN_SEED: &[(&str, f32)] = &[
        // Everyday English
        ("the", -1.0), ("and", -1.1), ("for", -1.2), ("that", -1.3), ("with", -1.3), ("this", -1.3),
        ("from", -1.4), ("have", -1.4), ("not", -1.4), ("but", -1.5), ("what", -1.5), ("all", -1.5),
        ("were", -1.6), ("when", -1.6), ("your", -1.5), ("can", -1.4), ("said", -1.7), ("there", -1.6),
        ("use", -1.6), ("each", -1.8), ("which", -1.7), ("how", -1.5), ("their", -1.7), ("will", -1.4),
        ("about", -1.5), ("out", -1.6), ("many", -1.7), ("then", -1.6), ("them", -1.7), ("would", -1.5),
        ("like", -1.4), ("time", -1.5), ("just", -1.4), ("know", -1.5), ("take", -1.6), ("people", -1.7),
        ("into", -1.6), ("year", -1.7), ("good", -1.4), ("some", -1.5), ("could", -1.6), ("see", -1.5),
        ("other", -1.6), ("than", -1.7), ("now", -1.5), ("look", -1.6), ("only", -1.6), ("come", -1.6),
        ("its", -1.7), ("over", -1.6), ("think", -1.5), ("also", -1.6), ("back", -1.6), ("after", -1.6),
        ("work", -1.5), ("first", -1.6), ("well", -1.6), ("way", -1.6), ("even", -1.7), ("new", -1.5),
        ("want", -1.5), ("because", -1.6), ("any", -1.6), ("these", -1.7), ("give", -1.7), ("day", -1.6),
        ("most", -1.7), ("hello", -1.3), ("world", -1.4), ("thanks", -1.4), ("thank", -1.5), ("please", -1.5),
        ("sorry", -1.6), ("sure", -1.5), ("okay", -1.5), ("ok", -1.4), ("yes", -1.5), ("maybe", -1.7),
        ("today", -1.6), ("tomorrow", -1.7), ("yesterday", -1.9), ("morning", -1.8), ("night", -1.8),
        ("meeting", -1.6), ("schedule", -1.8), ("plan", -1.7), ("idea", -1.7), ("check", -1.5),
        ("review", -1.5), ("update", -1.5), ("ready", -1.7), ("done", -1.5), ("next", -1.5),
        ("better", -1.6), ("fast", -1.6), ("slow", -1.8), ("clean", -1.7), ("simple", -1.7),
        ("custom", -1.6), ("smart", -1.7), ("local", -1.5), ("model", -1.4), ("train", -1.6),
        ("training", -1.6), ("dataset", -1.6), ("datasets", -1.7), ("english", -1.5), ("chinese", -1.5),
        ("switch", -1.6), ("auto", -1.6), ("predict", -1.6), ("prediction", -1.6), ("predictions", -1.7),
        ("candidate", -1.7), ("candidates", -1.7), ("accept", -1.7), ("learn", -1.6), ("learning", -1.6),
        ("user", -1.5), ("users", -1.6), ("option", -1.7), ("options", -1.8), ("setting", -1.8), ("settings", -1.7),

        // Tech / Software / Code-Switching vocabulary (heavily mixed in Chinese tech chat!)
        ("bug", -1.2), ("bugs", -1.6), ("fix", -1.2), ("fixed", -1.6), ("push", -1.3), ("pull", -1.4),
        ("commit", -1.2), ("merge", -1.3), ("rebase", -1.7), ("branch", -1.5), ("PR", -1.1), ("git", -1.3),
        ("github", -1.4), ("code", -1.3), ("coding", -1.7), ("build", -1.4), ("compile", -1.5), ("cargo", -1.4),
        ("rust", -1.2), ("python", -1.3), ("cpp", -1.6), ("cmake", -1.8), ("ninja", -1.8), ("lld", -1.9),
        ("test", -1.3), ("tests", -1.5), ("testing", -1.6), ("bench", -1.7), ("benchmark", -1.5),
        ("debug", -1.4), ("log", -1.5), ("logs", -1.7), ("error", -1.4), ("crash", -1.5), ("panic", -1.6),
        ("deploy", -1.4), ("release", -1.5), ("version", -1.5), ("install", -1.5), ("installer", -1.5),
        ("windows", -1.3), ("linux", -1.5), ("macos", -1.7), ("android", -1.5), ("microsoft", -1.4),
        ("ime", -1.3), ("IME", -1.2), ("tsf", -1.5), ("TSF", -1.4), ("dll", -1.5), ("DLL", -1.4),
        ("ipc", -1.5), ("IPC", -1.4), ("pipe", -1.6), ("api", -1.4), ("API", -1.3), ("sdk", -1.6), ("SDK", -1.5),
        ("ui", -1.4), ("UI", -1.3), ("ux", -1.6), ("UX", -1.5), ("uwp", -1.7), ("UWP", -1.6),
        ("cpu", -1.4), ("CPU", -1.3), ("gpu", -1.4), ("GPU", -1.3), ("ram", -1.6), ("RAM", -1.5),
        ("vram", -1.7), ("VRAM", -1.6), ("cache", -1.4), ("latency", -1.4), ("memory", -1.5),
        ("server", -1.4), ("client", -1.4), ("daemon", -1.5), ("process", -1.5), ("thread", -1.5), ("async", -1.5),
        ("struct", -1.5), ("enum", -1.6), ("trait", -1.6), ("impl", -1.6), ("fn", -1.7), ("pub", -1.7),
        ("vec", -1.7), ("string", -1.6), ("slice", -1.7), ("hash", -1.7), ("trie", -1.6), ("lattice", -1.6),
        ("token", -1.5), ("tokens", -1.6), ("vocab", -1.6), ("int8", -1.6), ("INT8", -1.5), ("fp16", -1.7),
        ("onnx", -1.6), ("ONNX", -1.5), ("pytorch", -1.5), ("qwen", -1.5), ("Qwen", -1.4), ("rwkv", -1.6),
        ("llm", -1.4), ("LLM", -1.3), ("slm", -1.7), ("SLM", -1.6), ("ai", -1.3), ("AI", -1.2),
        ("knn", -1.7), ("kNN", -1.6), ("gru", -1.7), ("GRU", -1.6), ("transformer", -1.5),
        ("file", -1.5), ("path", -1.6), ("json", -1.5), ("yaml", -1.6), ("toml", -1.6), ("sqlite", -1.6),
        ("pdf", -1.5), ("PDF", -1.4), ("url", -1.6), ("URL", -1.5), ("http", -1.5), ("https", -1.6),
        ("email", -1.6), ("slack", -1.7), ("discord", -1.6), ("wechat", -1.6), ("chrome", -1.5),
        ("vscode", -1.5), ("terminal", -1.6), ("keyboard", -1.6), ("shortcut", -1.7), ("hotkey", -1.7),
        ("shift", -1.6), ("tab", -1.5), ("space", -1.5), ("enter", -1.5), ("backspace", -1.7),
        ("tricky", -1.8), ("weird", -1.8), ("nice", -1.5), ("cool", -1.5), ("awesome", -1.6),
        ("issue", -1.5), ("issues", -1.6), ("feature", -1.5), ("refactor", -1.6), ("perf", -1.6),
        ("benchmarking", -1.8), ("profile", -1.6), ("config", -1.5), ("default", -1.5), ("status", -1.6),
    ];

    for &(word, lp) in EN_SEED {
        en.insert(word, lp);
    }

    // --- 3. Seed Bigram & Trigram Transitions (ZH, EN, and Bilingual ZH↔EN!) ---
    const BIGRAMS: &[(&str, &str, f32)] = &[
        // Everyday Chinese next-word flows
        ("我们", "明天", -0.9), ("我们", "一起", -1.1), ("我们", "可以", -1.2), ("我们", "现在", -1.3), ("我们", "先看看", -1.5),
        ("明天", "去公司", -0.9), ("明天", "有时间", -1.1), ("明天", "见", -1.3), ("明天", "下午", -1.4), ("明天", "早上", -1.5),
        ("今天", "天气", -0.8), ("今天", "下午", -1.2), ("今天", "晚上", -1.3), ("今天", "加班", -1.6), ("今天", "有时间", -1.7),
        ("天气", "真好", -0.8), ("天气", "不错", -1.1), ("天气", "很", -1.5),
        ("你好", "世界", -1.0), ("你好", "吗", -1.2), ("你好", "请问", -1.6),
        ("谢谢", "你", -1.0), ("谢谢", "大家", -1.3), ("谢谢", "帮忙", -1.4),
        ("这个", "问题", -0.8), ("这个", "功能", -1.0), ("这个", "bug", -1.1), ("这个", "方案", -1.2), ("这个", "PR", -1.3),
        ("问题", "怎么", -0.9), ("问题", "解决", -1.1), ("问题", "已经", -1.3), ("问题", "不大", -1.6),
        ("怎么", "解决", -0.9), ("怎么", "办", -1.1), ("怎么", "fix", -1.2), ("怎么", "做", -1.3), ("怎么", "写", -1.4),
        ("可以", "帮我", -1.0), ("可以", "看看", -1.1), ("可以", "试试", -1.2), ("可以", "直接", -1.5), ("可以", "先", -1.4),
        ("帮我", "看看", -0.8), ("帮我", "一下", -1.0), ("帮我", "review", -1.2), ("帮我", "测试", -1.4),
        ("我", "刚", -1.2), ("我", "觉得", -1.0), ("我", "想", -1.1), ("我", "现在", -1.3), ("我", "明天", -1.4),
        ("我刚", "写完", -0.9), ("我刚", "push", -1.0), ("我刚", "发给", -1.3), ("我刚", "测试", -1.4),
        ("刚", "写完", -0.9), ("刚", "push", -1.0), ("刚", "commit", -1.2), ("刚", "修完", -1.5),
        ("写完", "这个", -0.9), ("写完", "代码", -1.0), ("写完", "PR", -1.1), ("写完", "文档", -1.3),
        ("push", "了一个", -0.9), ("push", "到", -1.2), ("push", "上去", -1.3),
        ("了一个", "commit", -0.8), ("了一个", "PR", -0.9), ("了一个", "bug", -1.1), ("了一个", "新", -1.3),
        ("bug", "怎么", -0.9), ("bug", "已经", -1.1), ("bug", "太", -1.4), ("bug", "修", -1.5),
        ("PR", "已经", -1.0), ("PR", "merge", -1.1), ("PR", "帮我", -1.3), ("PR", "看看", -1.4),
        ("已经", "解决", -0.9), ("已经", "完成", -1.1), ("已经", "写完", -1.2), ("已经", "merge", -1.3), ("已经", "部署", -1.4),
        ("现在", "可以", -1.0), ("现在", "开始", -1.2), ("现在", "去", -1.3), ("现在", "测试", -1.5),
        ("一起", "吃饭", -0.9), ("一起", "看看", -1.1), ("一起", "去", -1.2), ("一起", "开会", -1.4),
        ("微软", "拼音", -0.7), ("输入法", "体验", -1.1), ("输入法", "性能", -1.2), ("输入法", "预测", -1.2),
        ("本地", "模型", -0.8), ("训练", "一个", -1.0), ("训练", "模型", -1.1),
        ("中文", "和", -1.0), ("中文", "英文", -1.1), ("英文", "切换", -1.0),
        ("没", "问题", -0.7), ("没有", "问题", -0.9), ("不", "知道", -0.9), ("不", "错", -1.0),
        ("感觉", "不错", -1.0), ("感觉", "很", -1.1), ("感觉", "有点", -1.2),
        ("有点", "tricky", -1.2), ("有点", "慢", -1.1), ("有点", "难", -1.2), ("有点", "问题", -1.3),
        ("去", "公司", -1.0), ("去", "吃饭", -1.1), ("去", "开会", -1.3),
        ("下午", "开会", -1.0), ("下午", "有时间", -1.2), ("下午", "见", -1.3),
        ("晚上", "一起", -1.0), ("晚上", "吃饭", -1.1), ("晚上", "回家", -1.3),
        ("等一下", "我", -1.0), ("等一下", "再", -1.2), ("好的", "没问题", -0.9), ("好的", "谢谢", -1.1),
        ("看看", "这个", -1.0), ("看看", "怎么", -1.2), ("看看", "效果", -1.3),
        ("试试", "看", -1.0), ("试试", "这个", -1.1),

        // English next-word flows
        ("hello", "world", -0.8), ("thank", "you", -0.7), ("good", "morning", -0.9), ("good", "night", -1.2),
        ("fix", "the", -0.9), ("fix", "this", -1.1), ("fix", "bug", -1.3),
        ("merge", "the", -0.9), ("merge", "PR", -1.0), ("push", "the", -1.0), ("push", "to", -1.1),
        ("run", "the", -0.9), ("run", "tests", -1.0), ("build", "from", -1.1),
        ("local", "model", -0.9), ("custom", "IME", -0.9), ("next", "word", -1.0),
        ("this", "bug", -1.1), ("this", "feature", -1.2), ("this", "is", -0.9),
        ("the", "model", -1.2), ("the", "installer", -1.3), ("the", "latency", -1.3),
    ];

    for &(w1, w2, lp) in BIGRAMS {
        lm.insert_bigram(w1, w2, lp);
    }

    const TRIGRAMS: &[(&str, &str, &str, f32)] = &[
        ("我们", "明天", "去公司", -0.6),
        ("我们", "明天", "一起", -0.9),
        ("我们", "明天", "开会", -1.1),
        ("今天", "天气", "真好", -0.5),
        ("今天", "天气", "不错", -0.9),
        ("这个", "问题", "怎么", -0.6),
        ("问题", "怎么", "解决", -0.5),
        ("这个", "bug", "怎么", -0.6),
        ("bug", "怎么", "fix", -0.5),
        ("我刚", "push", "了一个", -0.5),
        ("push", "了一个", "commit", -0.5),
        ("push", "了一个", "PR", -0.7),
        ("可以", "帮我", "看看", -0.6),
        ("可以", "帮我", "review", -0.8),
        ("写完", "这个", "功能", -0.7),
        ("写完", "这个", "PR", -0.8),
        ("这个", "功能", "已经", -0.8),
        ("我们", "一起", "吃饭", -0.7),
        ("明天", "下午", "开会", -0.7),
    ];

    for &(w1, w2, w3, lp) in TRIGRAMS {
        lm.insert_trigram(w1, w2, w3, lp);
    }
}

/// Load a Rime-style `.dict.yaml` or tab-separated `word\tpinyin[\tfreq]` file into `PinyinLexicon`.
pub fn load_zh_tsv_file(path: &Path, zh: &mut PinyinLexicon) -> io::Result<usize> {
    let content = fs::read_to_string(path)?;
    let mut loaded = 0usize;
    let mut in_yaml_header = false;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "---" {
            in_yaml_header = true;
            continue;
        }
        if line == "..." {
            in_yaml_header = false;
            continue;
        }
        if in_yaml_header {
            continue;
        }
        let mut cols = line.split('\t');
        let Some(word) = cols.next() else { continue };
        let Some(py) = cols.next() else { continue };
        let freq: f32 = cols
            .next()
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(100.0)
            .max(1.0);
        // Convert raw frequency to a well-scaled negative log probability.
        let log_prob = (freq / 1_000_000.0).ln().clamp(-12.0, -0.5);
        zh.insert(py, word, log_prob);
        loaded += 1;
    }

    Ok(loaded)
}

/// Load an English frequency list (`word freq` or `word\tfreq`, e.g., `hermitdave/FrequencyWords`).
pub fn load_en_freq_file(path: &Path, en: &mut EnglishTrie) -> io::Result<usize> {
    let content = fs::read_to_string(path)?;
    let mut loaded = 0usize;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(word) = parts.next() else { continue };
        if !word.bytes().all(|b| b.is_ascii_graphic()) {
            continue;
        }
        let freq: f32 = parts
            .next()
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(100.0)
            .max(1.0);
        let log_prob = (freq / 5_000_000.0).ln().clamp(-12.0, -0.8);
        en.insert(word, log_prob);
        loaded += 1;
    }
    Ok(loaded)
}
