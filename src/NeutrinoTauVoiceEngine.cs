using System.Runtime.InteropServices;
using System.Text.Json;
using System.Text.Json.Serialization;
using TuneLab.Foundation;
using TuneLab.SDK;

namespace NeutrinoTau;

public unsafe sealed class NeutrinoTauVoiceEngine : IVoiceSynthesisEngine, IExtensionSettings
{
    public IReadOnlyOrderedMap<string, VoiceSourceInfo> VoiceSourceInfos => _voiceSourceInfos;

    public ObjectConfig GetSettingsConfig(IExtensionSettingsContext context)
    {
        var properties = new OrderedMap<PropertyKey, IControllerConfig>
        {
            { (NeutrinoPathSettingKey, "NEUTRINO Path"), PathPickerConfig.CreateFolder() },
            { (PreserveSynthesisFilesSettingKey, "Preserve synthesis files"), CheckBoxConfig.Create(false) },
            {
                (SingerBackgroundsSettingKey, "Singer backgrounds (restart required)"),
                ListConfig.Create(
                    Enumerable.Repeat<IControllerConfig>(
                        SingerBackgroundConfig,
                        context.Settings.GetValue(SingerBackgroundsSettingKey, PropertyArray.Empty).Count
                    ).ToArray(),
                    [new AddableElement(SingerBackgroundConfig)]
                )
            },
        };
        return ObjectConfig.Create(properties);
    }

    public void ApplySettings(PropertyObject settings)
    {
        var neutrinoPath = settings.GetString(NeutrinoPathSettingKey, string.Empty);
        var preserveSynthesisFiles = settings.GetBoolean(PreserveSynthesisFilesSettingKey, false);
        var singerBackgrounds = new Dictionary<string, string>();
        foreach (var entry in settings.GetValue(SingerBackgroundsSettingKey, PropertyArray.Empty))
        {
            entry.ToObject(out var background);
            var imagePath = background!.GetString("image");
            if (string.IsNullOrWhiteSpace(imagePath))
                continue;

            var singerId = background.GetString("singer_id");
            ArgumentException.ThrowIfNullOrWhiteSpace(singerId);
            if (!Path.IsPathFullyQualified(imagePath) || !File.Exists(imagePath))
                throw new FileNotFoundException($"Select an existing background image for singer '{singerId}'.", imagePath);
            if (!singerBackgrounds.TryAdd(singerId, imagePath))
                throw new ArgumentException($"A background is already configured for singer '{singerId}'.");
        }
        if (
          _nativeEngine != null
          && (neutrinoPath != _neutrinoPath || preserveSynthesisFiles != _preserveSynthesisFiles
              || singerBackgrounds.Count != _singerBackgrounds.Count
              || singerBackgrounds.Any(pair => !_singerBackgrounds.TryGetValue(pair.Key, out var path) || path != pair.Value))
        )
        {
            TuneLabContext.Global.GetLogger().Info(
              "The updated Neutrino Tau settings will be applied after restarting TuneLab."
            );
        }
        _neutrinoPath = neutrinoPath;
        _preserveSynthesisFiles = preserveSynthesisFiles;
        _singerBackgrounds = singerBackgrounds;
    }

    public void Init()
    {
        if (string.IsNullOrWhiteSpace(_neutrinoPath))
        {
            throw new InvalidOperationException(
              "NEUTRINO path is not configured. Set it in Settings > Extensions."
            );
        }

        var enginePath = Path.GetDirectoryName(typeof(NeutrinoTauVoiceEngine).Assembly.Location);
        if (enginePath == null)
        {
            throw new InvalidOperationException("Failed to locate the Neutrino Tau extension directory.");
        }

        TuneLabContext.Global.GetLogger().Info($"Initializing Neutrino Tau voice engine at: {enginePath}");

        var enginePathBytes = System.Text.Encoding.UTF8.GetBytes(enginePath + "\0");
        var neutrinoPathBytes = System.Text.Encoding.UTF8.GetBytes(_neutrinoPath + "\0");
        fixed (byte* enginePathPtr = enginePathBytes)
        fixed (byte* neutrinoPathPtr = neutrinoPathBytes)
        {
            byte* errorPtr = null;
            _nativeEngine = Native.NativeMethods.neutrino_tau_create_engine(
              enginePathPtr,
              neutrinoPathPtr,
              _preserveSynthesisFiles ? (byte)1 : (byte)0,
              &errorPtr
            );
            if (_nativeEngine == null)
            {
                var error = errorPtr != null ? Marshal.PtrToStringUTF8((IntPtr)errorPtr) : "Unknown error";
                if (errorPtr != null)
                {
                    Native.NativeMethods.neutrino_tau_free_c_string(errorPtr);
                }
                throw new InvalidOperationException(error);
            }
        }

        try
        {
            LoadVoiceSources();
        }
        catch
        {
            Destroy();
            throw;
        }
    }

    public void Destroy()
    {
        if (_nativeEngine != null)
        {
            Native.NativeMethods.neutrino_tau_destroy_engine(_nativeEngine);
            _nativeEngine = null;
        }
        _voiceSourceInfos.Clear();
    }

    public IVoiceSynthesisSession CreateSession(IVoiceSynthesisContext context)
    {
        if (_nativeEngine == null)
        {
            throw new InvalidOperationException("Native engine is not initialized.");
        }
        return new NeutrinoTauSynthesisSession(context, _nativeEngine);
    }

    public IReadOnlyOrderedMap<PropertyKey, AutomationConfig> GetAutomationConfigs(
      IVoiceSynthesisPartPropertyContext context) => EmptyAutomationConfigs;

    public IReadOnlyOrderedMap<PropertyKey, AutomationConfig> GetSynthesizedParameterConfigs(
      IVoiceSynthesisPartPropertyContext context) => EmptyAutomationConfigs;

    public ObjectConfig GetPartPropertyConfig(IVoiceSynthesisPartPropertyContext context) =>
      PartPropertyConfig;

    public ObjectConfig GetNotePropertyConfig(IVoiceSynthesisNotePropertyContext context) =>
      EmptyPropertyConfig;

    public IReadOnlyMap<int, ObjectConfig> GetPhonemePropertyConfigs(
      IVoiceSynthesisNotePropertyContext context) => EmptyPhonemePropertyConfigs;

    private void LoadVoiceSources()
    {
        if (_nativeEngine == null)
        {
            throw new InvalidOperationException("Native engine is not initialized.");
        }

        byte* errorPtr = null;
        var voicesJsonPtr = Native.NativeMethods.neutrino_tau_load_voice_sources_json(_nativeEngine, &errorPtr);
        if (voicesJsonPtr == null)
        {
            var error = errorPtr != null
              ? Marshal.PtrToStringUTF8((IntPtr)errorPtr)
              : "Failed to load voice sources.";
            if (errorPtr != null)
            {
                Native.NativeMethods.neutrino_tau_free_c_string(errorPtr);
            }
            throw new InvalidOperationException(error);
        }

        try
        {
            var voicesJson = Marshal.PtrToStringUTF8((IntPtr)voicesJsonPtr);
            if (voicesJson == null)
            {
                throw new InvalidOperationException("Failed to decode the voice source payload.");
            }

            var voices = JsonSerializer.Deserialize<List<NativeVoiceSource>>(voicesJson);
            if (voices == null)
            {
                throw new JsonException("Failed to parse the voice source payload.");
            }

            _voiceSourceInfos.Clear();
            foreach (var voice in voices)
            {
                _voiceSourceInfos.Add(
                  voice.Id,
                  new VoiceSourceInfo
                  {
                      Name = voice.Name,
                      Description = voice.Description,
                      Portrait = _singerBackgrounds.TryGetValue(voice.Id, out var imagePath)
                          ? new FileImageResource(imagePath)
                          : null,
                  }
                );
            }
        }
        finally
        {
            Native.NativeMethods.neutrino_tau_free_c_string(voicesJsonPtr);
            if (errorPtr != null)
            {
                Native.NativeMethods.neutrino_tau_free_c_string(errorPtr);
            }
        }
    }

    private sealed class NativeVoiceSource
    {
        [JsonPropertyName("id")]
        public required string Id { get; init; }

        [JsonPropertyName("name")]
        public required string Name { get; init; }

        [JsonPropertyName("description")]
        public required string Description { get; init; }
    }

    private Native.CEngine* _nativeEngine;
    private string _neutrinoPath = string.Empty;
    private bool _preserveSynthesisFiles;
    private Dictionary<string, string> _singerBackgrounds = [];
    private readonly OrderedMap<string, VoiceSourceInfo> _voiceSourceInfos = [];

    private const string NeutrinoPathSettingKey = "neutrino_path";
    private const string PreserveSynthesisFilesSettingKey = "preserve_synthesis_files";
    private const string SingerBackgroundsSettingKey = "singer_backgrounds";
    private static readonly ObjectConfig SingerBackgroundConfig = ObjectConfig.Create(
        new OrderedMap<PropertyKey, IControllerConfig>
        {
            { ("singer_id", "Singer (model folder name)"), TextBoxConfig.Create() },
            {
                ("image", "Background image"),
                PathPickerConfig.CreateFile()
                    .AppendFileType("Images", "*.png", "*.jpg", "*.jpeg", "*.webp", "*.gif", "*.bmp")
            },
        }
    );
    private static readonly OrderedMap<PropertyKey, AutomationConfig> EmptyAutomationConfigs = [];
    private static readonly ObjectConfig PartPropertyConfig = ObjectConfig.Create(
      new OrderedMap<PropertyKey, IControllerConfig>
      {
      { "styleShift", SliderConfig.Integer(0, -24, 24) },
      { "waveformStyleShift", SliderConfig.Integer(0, -24, 24) },
      { "pitchShiftCents", SliderConfig.Linear(0, -2400, 2400) },
      }
    );
    private static readonly ObjectConfig EmptyPropertyConfig = ObjectConfig.Create([]);
    private static readonly IReadOnlyMap<int, ObjectConfig> EmptyPhonemePropertyConfigs =
      Map<int, ObjectConfig>.Empty;
}
