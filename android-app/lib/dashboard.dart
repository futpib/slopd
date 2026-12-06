import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';

import 'control.dart';
import 'dialogs.dart';
import 'events_page.dart';
import 'graveyard_page.dart';
import 'models.dart';
import 'operations.dart';
import 'pane_page.dart';
import 'ui.dart';

export 'models.dart';

class Dashboard extends StatefulWidget {
  const Dashboard({
    super.key,
    required this.api,
    required this.name,
    required this.connection,
  });

  final ControlConnection api;
  final String name, connection;

  @override
  State<Dashboard> createState() => _DashboardState();
}

class _DashboardState extends State<Dashboard> with WidgetsBindingObserver {
  final search = TextEditingController();
  final paneViewStates = <String, PaneViewState>{};
  List<PaneInfo> panes = const [];
  DaemonStatus? status;
  ClientInfo? info;
  String error = '', stateFilter = 'all', sort = 'activity';
  String? tagFilter;
  bool loading = false, refreshing = false, active = true, childOpen = false;
  bool refreshingStatus = false, refreshingInfo = false;
  String statusError = '', infoError = '';
  bool filtersExpanded = false;
  final detailsRevision = ValueNotifier(0);
  Timer? timer;

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addObserver(this);
    widget.api.addListener(_connectionChanged);
    search.addListener(_searchChanged);
    _resume();
  }

  @override
  void dispose() {
    timer?.cancel();
    detailsRevision.dispose();
    for (final state in paneViewStates.values) {
      state.dispose();
    }
    search.removeListener(_searchChanged);
    search.dispose();
    widget.api.removeListener(_connectionChanged);
    WidgetsBinding.instance.removeObserver(this);
    super.dispose();
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    active = state == AppLifecycleState.resumed;
    if (active) {
      _resume();
    } else {
      _stopPolling();
    }
  }

  void _searchChanged() => setState(() {});

  void _connectionChanged() {
    if (!mounted) return;
    setState(() {});
    if (widget.api.disconnected || widget.api.reconnecting) {
      _stopPolling();
    } else {
      _resume();
    }
  }

  void _resume() {
    if (!active ||
        childOpen ||
        widget.api.disconnected ||
        widget.api.reconnecting) {
      return;
    }
    timer ??= Timer.periodic(
      const Duration(seconds: 3),
      (_) => refresh(quiet: true),
    );
    refresh(quiet: panes.isNotEmpty);
  }

  void _stopPolling() {
    timer?.cancel();
    timer = null;
  }

  Future<void> _open(Widget page) async {
    childOpen = true;
    _stopPolling();
    try {
      await Navigator.of(
        context,
      ).push<void>(MaterialPageRoute(builder: (_) => page));
    } finally {
      childOpen = false;
      if (mounted) _resume();
    }
  }

  Future<void> refresh({bool quiet = false}) async {
    if (refreshing ||
        childOpen ||
        widget.api.disconnected ||
        widget.api.reconnecting) {
      return;
    }
    refreshing = true;
    unawaited(_refreshStatus());
    if (info == null) unawaited(_refreshInfo());
    if (!quiet && mounted) setState(() => loading = true);
    try {
      final result = await widget.api.command(['ps', '--json']);
      final values = (jsonDecode(result.stdout) as List)
          .map((value) => PaneInfo.fromJson(value as Map<String, dynamic>))
          .toList();
      if (mounted) {
        setState(() {
          panes = values;
          error = '';
        });
      }
    } on ConnectionLost {
      if (mounted) setState(() {});
    } catch (exception) {
      if (mounted) setState(() => error = 'Refresh failed: $exception');
    } finally {
      refreshing = false;
      if (!quiet && mounted) setState(() => loading = false);
    }
  }

  Future<void> _refreshStatus() async {
    if (refreshingStatus) return;
    refreshingStatus = true;
    try {
      final result = await widget.api.command(['status', '--json']);
      final next = DaemonStatus.fromJson(
        jsonDecode(result.stdout) as Map<String, dynamic>,
      );
      if (mounted) {
        setState(() {
          status = next;
          statusError = '';
        });
      }
    } on ConnectionLost {
      // The connection owns transport status; keep the last known diagnostics.
    } catch (exception) {
      if (mounted) {
        setState(() => statusError = 'Server status unavailable: $exception');
      }
    } finally {
      refreshingStatus = false;
      if (mounted) detailsRevision.value++;
    }
  }

  Future<void> _refreshInfo() async {
    if (refreshingInfo) return;
    refreshingInfo = true;
    try {
      final result = await widget.api.command(['info', '--json']);
      final next = ClientInfo.fromJson(
        jsonDecode(result.stdout) as Map<String, dynamic>,
      );
      if (mounted) {
        setState(() {
          info = next;
          infoError = '';
        });
      }
    } on ConnectionLost {
      // The connection owns transport status; keep the last known diagnostics.
    } catch (exception) {
      if (mounted) {
        setState(() => infoError = 'Server details unavailable: $exception');
      }
    } finally {
      refreshingInfo = false;
      if (mounted) detailsRevision.value++;
    }
  }

  Future<void> reconnect() async {
    setState(() => error = '');
    try {
      await widget.api.reconnect();
      info = null;
      _resume();
    } catch (exception) {
      if (mounted) setState(() => error = '$exception');
    }
  }

  Future<void> runPane() async {
    final options = await showLaunchDialog(context);
    if (options == null || !mounted) return;
    setState(() {
      loading = true;
      error = '';
    });
    try {
      final result = await widget.api.command(
        options.runArguments(),
        timeout: Duration(
          seconds: options.noWait ? 45 : options.readyTimeout + 20,
        ),
      );
      await refresh(quiet: true);
      if (mounted) {
        final paneId = result.stdout.trim();
        ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(
            content: Text(options.noWait ? 'Created $paneId' : 'Ready $paneId'),
          ),
        );
      }
    } catch (exception) {
      if (mounted) setState(() => error = '$exception');
    } finally {
      if (mounted) setState(() => loading = false);
    }
  }

  Future<void> sendFiltered() async {
    final options = await showSendDialog(context);
    if (options == null || !mounted) return;
    setState(() => loading = true);
    try {
      final result = await widget.api.command(
        options.arguments(),
        timeout: Duration(seconds: options.timeout + 15),
      );
      if (mounted) {
        final ids = result.stdout
            .trim()
            .split('\n')
            .where((value) => value.isNotEmpty);
        ScaffoldMessenger.of(
          context,
        ).showSnackBar(SnackBar(content: Text('Sent to ${ids.join(', ')}')));
      }
    } catch (exception) {
      if (mounted) setState(() => error = '$exception');
    } finally {
      if (mounted) setState(() => loading = false);
    }
  }

  Future<void> forkPane(PaneInfo pane) async {
    final options = await showLaunchDialog(context, fork: true);
    if (options == null || !mounted) return;
    setState(() => loading = true);
    try {
      final result = await widget.api.command(
        options.forkArguments(pane.id),
        timeout: Duration(
          seconds: options.noWait ? 45 : options.readyTimeout + 20,
        ),
      );
      await refresh(quiet: true);
      if (mounted) {
        ScaffoldMessenger.of(context).showSnackBar(
          SnackBar(content: Text('Forked ${result.stdout.trim()}')),
        );
      }
    } catch (exception) {
      if (mounted) setState(() => error = '$exception');
    } finally {
      if (mounted) setState(() => loading = false);
    }
  }

  Future<void> manageTags(PaneInfo pane) async {
    final next = await showTagsDialog(context, pane.tags);
    if (next == null || !mounted) return;
    final current = pane.tags.toSet(), desired = next.toSet();
    try {
      for (final tag in current.difference(desired)) {
        await widget.api.command(['untag', pane.id, tag]);
      }
      for (final tag in desired.difference(current)) {
        await widget.api.command(['tag', pane.id, tag]);
      }
      await refresh();
    } catch (exception) {
      if (mounted) setState(() => error = '$exception');
    }
  }

  Future<void> interrupt(PaneInfo pane) async {
    try {
      await widget.api.command(['interrupt', pane.id]);
      await refresh();
    } catch (exception) {
      if (mounted) setState(() => error = '$exception');
    }
  }

  Future<void> kill(PaneInfo pane) async {
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (context) => AlertDialog(
        title: Text('Kill ${pane.id}?'),
        content: Text(pane.title),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(context, false),
            child: const Text('Cancel'),
          ),
          FilledButton(
            onPressed: () => Navigator.pop(context, true),
            child: const Text('Kill'),
          ),
        ],
      ),
    );
    if (confirmed != true) return;
    try {
      await widget.api.command(['kill', pane.id]);
      await refresh();
    } catch (exception) {
      if (mounted) setState(() => error = '$exception');
    }
  }

  Future<void> backup() async => _mutation(['backup']);

  Future<void> restore() async {
    final tags = TextEditingController();
    String? validation;
    final selectedTags = await showInputDialog<List<String>>(
      context: context,
      builder: (context) => StatefulBuilder(
        builder: (context, setDialogState) {
          final compact =
              MediaQuery.sizeOf(context).height -
                  MediaQuery.viewInsetsOf(context).bottom <
              280;
          final actions = [
            TextButton(
              onPressed: () => Navigator.pop(context),
              child: const Text('Cancel'),
            ),
            FilledButton(
              onPressed: () {
                final tagNames = nonEmptyLines(tags.text).toSet().toList();
                if (tagNames.any(
                  (tag) => !RegExp(r'^[A-Za-z0-9_-]+$').hasMatch(tag),
                )) {
                  setDialogState(
                    () => validation = 'One or more tags are invalid.',
                  );
                  return;
                }
                Navigator.pop(context, tagNames);
              },
              child: const Text('Restore'),
            ),
          ];
          return AlertDialog(
            insetPadding: compact
                ? const EdgeInsets.symmetric(horizontal: 16, vertical: 4)
                : null,
            titlePadding: compact
                ? const EdgeInsets.fromLTRB(16, 4, 8, 0)
                : null,
            title: compact
                ? Row(
                    children: [
                      Expanded(
                        child: Text(
                          'Restore checkpoint?',
                          style: Theme.of(context).textTheme.titleMedium,
                        ),
                      ),
                      ...actions,
                    ],
                  )
                : const Text('Restore checkpoint?'),
            contentPadding: compact
                ? const EdgeInsets.fromLTRB(16, 4, 16, 8)
                : null,
            content: SingleChildScrollView(
              child: Column(
                mainAxisSize: MainAxisSize.min,
                children: [
                  if (!compact) ...[
                    const Text(
                      'Sessions already running are skipped. Missing retained sessions are re-spawned.',
                    ),
                    const SizedBox(height: 16),
                  ],
                  TextField(
                    key: const ValueKey('restore-tags'),
                    controller: tags,
                    minLines: 1,
                    maxLines: compact ? 2 : 4,
                    autocorrect: false,
                    decoration: InputDecoration(
                      labelText: 'Additional tags (one per line)',
                      helperText: compact
                          ? null
                          : 'Letters, numbers, underscore, and hyphen',
                      isDense: compact,
                      contentPadding: compact
                          ? const EdgeInsets.symmetric(
                              horizontal: 12,
                              vertical: 8,
                            )
                          : null,
                      errorText: validation,
                    ),
                  ),
                ],
              ),
            ),
            actions: compact ? null : actions,
          );
        },
      ),
    );
    tags.dispose();
    if (selectedTags != null && mounted) {
      await _mutation([
        'restore',
        for (final tag in selectedTags) ...['--tag', tag],
      ], timeout: const Duration(seconds: 90));
    }
  }

  Future<void> _mutation(
    List<String> arguments, {
    Duration timeout = const Duration(seconds: 45),
  }) async {
    setState(() => loading = true);
    try {
      final result = await widget.api.command(arguments, timeout: timeout);
      await refresh(quiet: true);
      if (mounted) {
        ScaffoldMessenger.of(
          context,
        ).showSnackBar(SnackBar(content: Text(result.stdout.trim())));
      }
    } catch (exception) {
      if (mounted) setState(() => error = '$exception');
    } finally {
      if (mounted) setState(() => loading = false);
    }
  }

  Set<String> get tags => panes.expand((pane) => pane.tags).toSet();

  List<PaneInfo> get visiblePanes {
    final result = panes.where((pane) {
      return pane.matches(search.text) &&
          (stateFilter == 'all' || pane.state == stateFilter) &&
          (tagFilter == null || pane.tags.contains(tagFilter));
    }).toList();
    result.sort(switch (sort) {
      'title' => (a, b) => a.title.toLowerCase().compareTo(
        b.title.toLowerCase(),
      ),
      'created' => (a, b) => b.createdAt.compareTo(a.createdAt),
      'state' => (a, b) {
        final state = a.state.compareTo(b.state);
        return state == 0 ? b.lastActive.compareTo(a.lastActive) : state;
      },
      _ => (a, b) => b.lastActive.compareTo(a.lastActive),
    });
    return result;
  }

  Color stateColor(BuildContext context, String state) => switch (state) {
    'ready' => Colors.green,
    'busy' => Theme.of(context).colorScheme.primary,
    'awaiting_input' => Colors.amber,
    _ => Theme.of(context).colorScheme.onSurfaceVariant,
  };

  Future<void> showServerDetails() => showModalBottomSheet<void>(
    context: context,
    isScrollControlled: true,
    showDragHandle: true,
    builder: (context) => SafeArea(
      child: ValueListenableBuilder(
        valueListenable: detailsRevision,
        builder: (context, _, _) => SingleChildScrollView(
          padding: const EdgeInsets.fromLTRB(24, 0, 24, 24),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                'Server details',
                style: Theme.of(context).textTheme.titleLarge,
              ),
              const SizedBox(height: 12),
              if (statusError.isNotEmpty) ErrorBox(statusError),
              if (infoError.isNotEmpty) ErrorBox(infoError),
              if (status case final daemon?)
                SelectableText(
                  'Uptime: ${formatDuration(daemon.uptimeSeconds)}\n'
                  'Subscribers: ${daemon.subscribers}\n'
                  'Config generation: ${daemon.configGeneration}\n'
                  'Pending restore: ${daemon.pendingRestore ?? 0}',
                )
              else if (refreshingStatus)
                const Text('Loading server status…'),
              const SizedBox(height: 12),
              if (info case final client?)
                SelectableText(
                  'slopctl: ${client.version} (${client.commit})\n'
                  'Config: ${client.configPath}\n'
                  'Socket: ${client.socketPath}\n'
                  'Capabilities: ${client.capabilities.join(', ')}',
                  style: mono,
                )
              else if (refreshingInfo)
                const Text('Loading server details…'),
            ],
          ),
        ),
      ),
    ),
  );

  Widget agentRow(PaneInfo pane, {required bool compact}) => Card(
    key: ValueKey('agent-${pane.id}'),
    child: ListTile(
      contentPadding: const EdgeInsets.fromLTRB(12, 2, 0, 2),
      title: Row(
        children: [
          Expanded(
            child: Text(
              pane.title,
              maxLines: 1,
              overflow: TextOverflow.ellipsis,
            ),
          ),
          const SizedBox(width: 8),
          Text(
            pane.state.replaceAll('_', ' '),
            style: Theme.of(context).textTheme.labelSmall?.copyWith(
              color: stateColor(context, pane.state),
            ),
          ),
        ],
      ),
      subtitle: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(
            pane.directory.isEmpty
                ? '${pane.id} · ${pane.backend}'
                : pane.directory,
            maxLines: 1,
            overflow: TextOverflow.ellipsis,
          ),
          if (!compact && pane.tags.isNotEmpty)
            Tooltip(
              message: pane.tags.join(', '),
              child: Text(
                '${pane.tags.take(2).join(' · ')}${pane.tags.length > 2 ? ' · +${pane.tags.length - 2}' : ''}',
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: Theme.of(context).textTheme.labelSmall,
              ),
            ),
        ],
      ),
      onTap: () {
        final key = '${pane.id}:${pane.sessionId}';
        _open(
          PanePage(
            api: widget.api,
            pane: pane,
            viewState: paneViewStates.putIfAbsent(key, PaneViewState.new),
          ),
        );
      },
      trailing: PopupMenuButton<String>(
        onSelected: (value) => switch (value) {
          'fork' => forkPane(pane),
          'tags' => manageTags(pane),
          'interrupt' => interrupt(pane),
          'kill' => kill(pane),
          _ => Future<void>.value(),
        },
        itemBuilder: (_) => const [
          PopupMenuItem(value: 'fork', child: Text('Fork')),
          PopupMenuItem(value: 'tags', child: Text('Manage tags')),
          PopupMenuItem(value: 'interrupt', child: Text('Interrupt')),
          PopupMenuItem(value: 'kill', child: Text('Kill')),
        ],
      ),
    ),
  );

  @override
  Widget build(BuildContext context) {
    final availableTags = tags.toList()..sort();
    if (tagFilter != null && !availableTags.contains(tagFilter)) {
      tagFilter = null;
    }
    final shown = visiblePanes;
    final keyboardOpen = MediaQuery.viewInsetsOf(context).bottom > 0;
    final filtered =
        stateFilter != 'all' || tagFilter != null || sort != 'activity';
    final summary = [
      if (stateFilter != 'all') stateFilter.replaceAll('_', ' '),
      if (tagFilter != null) 'Tag: $tagFilter',
      if (sort != 'activity') 'Sort: $sort',
    ].join(' · ');
    return Scaffold(
      appBar: keyboardOpen
          ? null
          : AppBar(
              title: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(widget.name),
                  Text(
                    widget.connection,
                    style: Theme.of(context).textTheme.labelSmall,
                  ),
                ],
              ),
              actions: [
                IconButton(
                  tooltip: 'Server details',
                  onPressed: showServerDetails,
                  icon: const Icon(Icons.info_outline),
                ),
                PopupMenuButton<String>(
                  enabled:
                      !loading &&
                      !widget.api.disconnected &&
                      !widget.api.reconnecting,
                  onSelected: (value) => switch (value) {
                    'send' => sendFiltered(),
                    'events' => _open(EventsPage(api: widget.api)),
                    'backup' => backup(),
                    'restore' => restore(),
                    'graveyard' => _open(GraveyardPage(api: widget.api)),
                    'reconnect' => reconnect(),
                    _ => Future<void>.value(),
                  },
                  itemBuilder: (_) => const [
                    PopupMenuItem(value: 'send', child: Text('Send to panes')),
                    PopupMenuItem(
                      value: 'events',
                      child: Text('Events and waits'),
                    ),
                    PopupMenuItem(value: 'backup', child: Text('Back up now')),
                    PopupMenuItem(
                      value: 'restore',
                      child: Text('Restore checkpoint'),
                    ),
                    PopupMenuItem(
                      value: 'graveyard',
                      child: Text('Lifecycle graveyard'),
                    ),
                    PopupMenuItem(value: 'reconnect', child: Text('Reconnect')),
                  ],
                ),
                IconButton(
                  tooltip: 'Refresh',
                  onPressed: loading ? null : refresh,
                  icon: const Icon(Icons.refresh),
                ),
              ],
            ),
      floatingActionButton: keyboardOpen
          ? null
          : FloatingActionButton.extended(
              onPressed: loading || widget.api.disconnected ? null : runPane,
              icon: const Icon(Icons.add),
              label: const Text('Start agent'),
            ),
      body: SafeArea(
        child: RefreshIndicator(
          onRefresh: refresh,
          child: CustomScrollView(
            physics: const AlwaysScrollableScrollPhysics(),
            slivers: [
              SliverPadding(
                padding: const EdgeInsets.fromLTRB(12, 4, 12, 0),
                sliver: SliverToBoxAdapter(
                  child: Column(
                    children: [
                      if (widget.api.disconnected || widget.api.reconnecting)
                        Card(
                          color: Theme.of(context).colorScheme.errorContainer,
                          child: ListTile(
                            leading: const Icon(Icons.link_off),
                            title: Text(
                              widget.api.reconnecting
                                  ? 'Reconnecting…'
                                  : 'Connection lost',
                            ),
                            trailing: widget.api.reconnecting
                                ? const SizedBox.square(
                                    dimension: 22,
                                    child: CircularProgressIndicator(
                                      strokeWidth: 2,
                                    ),
                                  )
                                : TextButton(
                                    onPressed: reconnect,
                                    child: const Text('Reconnect'),
                                  ),
                          ),
                        ),
                      if (error.isNotEmpty) ErrorBox(error),
                      TextField(
                        controller: search,
                        decoration: InputDecoration(
                          labelText: 'Search agents',
                          isDense: true,
                          contentPadding: const EdgeInsets.all(12),
                          prefixIcon: const Icon(Icons.search),
                          suffixIcon: search.text.isEmpty
                              ? null
                              : IconButton(
                                  tooltip: 'Clear search',
                                  onPressed: search.clear,
                                  icon: const Icon(Icons.clear),
                                ),
                        ),
                      ),
                      if (!keyboardOpen || filtered)
                        Row(
                          children: [
                            Expanded(
                              child: Column(
                                crossAxisAlignment: CrossAxisAlignment.start,
                                mainAxisSize: MainAxisSize.min,
                                children: [
                                  Text(
                                    'Agents · ${shown.length}/${panes.length}',
                                  ),
                                  if (filtered)
                                    Text(
                                      summary,
                                      maxLines: 1,
                                      overflow: TextOverflow.ellipsis,
                                      style: Theme.of(
                                        context,
                                      ).textTheme.labelSmall,
                                    ),
                                ],
                              ),
                            ),
                            if (filtered)
                              TextButton(
                                onPressed: () => setState(() {
                                  stateFilter = 'all';
                                  tagFilter = null;
                                  sort = 'activity';
                                }),
                                child: const Text('Reset filters'),
                              ),
                            IconButton(
                              tooltip: 'Filters and sort',
                              onPressed: () => setState(
                                () => filtersExpanded = !filtersExpanded,
                              ),
                              icon: Icon(
                                filtersExpanded
                                    ? Icons.expand_less
                                    : Icons.tune,
                              ),
                            ),
                          ],
                        ),
                      if (filtersExpanded && !keyboardOpen)
                        Wrap(
                          spacing: 12,
                          runSpacing: 8,
                          children: [
                            DropdownButton<String>(
                              value: stateFilter,
                              items: const [
                                DropdownMenuItem(
                                  value: 'all',
                                  child: Text('All states'),
                                ),
                                DropdownMenuItem(
                                  value: 'ready',
                                  child: Text('Ready'),
                                ),
                                DropdownMenuItem(
                                  value: 'busy',
                                  child: Text('Busy'),
                                ),
                                DropdownMenuItem(
                                  value: 'awaiting_input',
                                  child: Text('Awaiting input'),
                                ),
                                DropdownMenuItem(
                                  value: 'booting_up',
                                  child: Text('Booting'),
                                ),
                              ],
                              onChanged: (value) =>
                                  setState(() => stateFilter = value ?? 'all'),
                            ),
                            SizedBox(
                              width: 200,
                              child: DropdownButton<String>(
                                value: tagFilter,
                                isExpanded: true,
                                items: [
                                  const DropdownMenuItem(
                                    child: Text('All tags'),
                                  ),
                                  for (final tag in availableTags)
                                    DropdownMenuItem(
                                      value: tag,
                                      child: Tooltip(
                                        message: tag,
                                        child: Text(
                                          tag,
                                          overflow: TextOverflow.ellipsis,
                                        ),
                                      ),
                                    ),
                                ],
                                onChanged: (value) =>
                                    setState(() => tagFilter = value),
                              ),
                            ),
                            DropdownButton<String>(
                              value: sort,
                              items: const [
                                DropdownMenuItem(
                                  value: 'activity',
                                  child: Text('Recent activity'),
                                ),
                                DropdownMenuItem(
                                  value: 'created',
                                  child: Text('Newest created'),
                                ),
                                DropdownMenuItem(
                                  value: 'title',
                                  child: Text('Title'),
                                ),
                                DropdownMenuItem(
                                  value: 'state',
                                  child: Text('State'),
                                ),
                              ],
                              onChanged: (value) =>
                                  setState(() => sort = value ?? 'activity'),
                            ),
                          ],
                        ),
                      if (loading && panes.isEmpty)
                        const Center(
                          child: Padding(
                            padding: EdgeInsets.all(48),
                            child: CircularProgressIndicator(),
                          ),
                        )
                      else if (shown.isEmpty)
                        EmptyState(
                          Icons.smart_toy_outlined,
                          panes.isEmpty
                              ? 'No managed agents'
                              : 'No matching agents',
                          panes.isEmpty
                              ? 'Start an agent on this server to manage it here.'
                              : 'Change the search or filters.',
                        ),
                    ],
                  ),
                ),
              ),
              SliverPadding(
                padding: EdgeInsets.fromLTRB(12, 4, 12, keyboardOpen ? 8 : 88),
                sliver: SliverList.builder(
                  itemCount: shown.length,
                  itemBuilder: (context, index) =>
                      agentRow(shown[index], compact: keyboardOpen),
                ),
              ),
            ],
          ),
        ),
      ),
    );
  }
}
